//! Frozen ABI definitions mirroring `freebsd-src/usr/src/sys/sys/klp.h`
//! and `docs/spec/bootless-updates.md`.

use std::mem::{align_of, size_of};

use object::{elf, Architecture, Object};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KlpArch {
    Aarch64,
    X86_64,
}

impl KlpArch {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "aarch64" | "arm64" => Ok(Self::Aarch64),
            "x86_64" | "amd64" => Ok(Self::X86_64),
            _ => Err(format!(
                "unsupported architecture '{s}' (expected aarch64 or x86_64)"
            )),
        }
    }

    pub fn from_object_arch(arch: Architecture) -> Result<Self, String> {
        match arch {
            Architecture::Aarch64 => Ok(Self::Aarch64),
            Architecture::X86_64 => Ok(Self::X86_64),
            other => Err(format!("unsupported ELF architecture {other:?}")),
        }
    }

    pub fn detect_from_elf_bytes(bytes: &[u8]) -> Result<Self, String> {
        let obj = object::File::parse(bytes).map_err(|e| format!("failed to parse ELF: {e}"))?;
        Self::from_object_arch(obj.architecture())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64",
            Self::X86_64 => "x86_64",
        }
    }

    pub fn object_arch(self) -> Architecture {
        match self {
            Self::Aarch64 => Architecture::Aarch64,
            Self::X86_64 => Architecture::X86_64,
        }
    }

    pub fn ld_emulation(self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64elf",
            Self::X86_64 => "elf_x86_64_fbsd",
        }
    }

    pub fn e_machine(self) -> u16 {
        match self {
            Self::Aarch64 => elf::EM_AARCH64,
            Self::X86_64 => elf::EM_X86_64,
        }
    }
}

pub const KLP_SELF_TARGET_OBJ: &str = "__klp_self__";

pub const KLP_FUNCS_SEC: &str = ".klp.funcs";
pub const KLP_RELOC_SEC: &str = ".klp.reloc";
pub const KLP_NOPATCH_SEC: &str = ".klp.nopatch";
pub const KLP_STUB_POOL_SEC: &str = ".klp_stub_pool";

pub const KLP_FUNC_DESC_MAGIC: u32 = 0x4b4c_5046; // "KLPF"
pub const KLP_FUNC_DESC_VERSION: u32 = 1;

pub const KLP_OBJ_NAME_MAX: usize = 64;
pub const KLP_SYM_NAME_MAX: usize = 128;
pub const KLP_PATCH_NAME_MAX: usize = 64;

pub const KLP_MAX_ELF_SIZE: usize = 16 * 1024 * 1024; // 16 MiB
pub const KLP_MAX_SIG_SIZE: usize = 4096;
pub const KLP_TIMEOUT_MIN_MS: u32 = 100;
pub const KLP_TIMEOUT_MAX_MS: u32 = 60_000;
pub const KLP_TIMEOUT_DEFAULT_MS: u32 = 15_000;

/// Descriptor entry in `.klp.funcs` (240 bytes, 8-byte aligned).
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KlpFuncDesc {
    pub magic: u32,
    pub version: u32,
    pub target_obj: [u8; KLP_OBJ_NAME_MAX],
    pub old_name: [u8; KLP_SYM_NAME_MAX],
    pub old_sympos: u64,
    pub new_addr: u64,
    pub old_size: u64,
    pub new_size: u64,
    pub flags: u32,
    pub reserved: u32,
}

impl KlpFuncDesc {
    pub fn to_le_bytes(&self) -> [u8; 240] {
        let mut out = [0u8; 240];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..72].copy_from_slice(&self.target_obj);
        out[72..200].copy_from_slice(&self.old_name);
        out[200..208].copy_from_slice(&self.old_sympos.to_le_bytes());
        out[208..216].copy_from_slice(&self.new_addr.to_le_bytes());
        out[216..224].copy_from_slice(&self.old_size.to_le_bytes());
        out[224..232].copy_from_slice(&self.new_size.to_le_bytes());
        out[232..236].copy_from_slice(&self.flags.to_le_bytes());
        out[236..240].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn from_le_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() != 240 {
            return None;
        }
        let mut target_obj = [0u8; KLP_OBJ_NAME_MAX];
        target_obj.copy_from_slice(&buf[8..72]);
        let mut old_name = [0u8; KLP_SYM_NAME_MAX];
        old_name.copy_from_slice(&buf[72..200]);
        Some(Self {
            magic: u32::from_le_bytes(buf[0..4].try_into().ok()?),
            version: u32::from_le_bytes(buf[4..8].try_into().ok()?),
            target_obj,
            old_name,
            old_sympos: u64::from_le_bytes(buf[200..208].try_into().ok()?),
            new_addr: u64::from_le_bytes(buf[208..216].try_into().ok()?),
            old_size: u64::from_le_bytes(buf[216..224].try_into().ok()?),
            new_size: u64::from_le_bytes(buf[224..232].try_into().ok()?),
            flags: u32::from_le_bytes(buf[232..236].try_into().ok()?),
            reserved: u32::from_le_bytes(buf[236..240].try_into().ok()?),
        })
    }
}

/// Descriptor entry in `.klp.reloc` (224 bytes, 8-byte aligned).
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KlpRelocDesc {
    pub target_obj: [u8; KLP_OBJ_NAME_MAX],
    pub sym_name: [u8; KLP_SYM_NAME_MAX],
    pub sympos: u64,
    pub patch_offset: u64,
    pub addend: i64,
    pub reloc_type: u32,
    pub reserved: u32,
}

impl KlpRelocDesc {
    pub fn to_le_bytes(&self) -> [u8; 224] {
        let mut out = [0u8; 224];
        out[0..64].copy_from_slice(&self.target_obj);
        out[64..192].copy_from_slice(&self.sym_name);
        out[192..200].copy_from_slice(&self.sympos.to_le_bytes());
        out[200..208].copy_from_slice(&self.patch_offset.to_le_bytes());
        out[208..216].copy_from_slice(&self.addend.to_le_bytes());
        out[216..220].copy_from_slice(&self.reloc_type.to_le_bytes());
        out[220..224].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn from_le_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() != 224 {
            return None;
        }
        let mut target_obj = [0u8; KLP_OBJ_NAME_MAX];
        target_obj.copy_from_slice(&buf[0..64]);
        let mut sym_name = [0u8; KLP_SYM_NAME_MAX];
        sym_name.copy_from_slice(&buf[64..192]);
        Some(Self {
            target_obj,
            sym_name,
            sympos: u64::from_le_bytes(buf[192..200].try_into().ok()?),
            patch_offset: u64::from_le_bytes(buf[200..208].try_into().ok()?),
            addend: i64::from_le_bytes(buf[208..216].try_into().ok()?),
            reloc_type: u32::from_le_bytes(buf[216..220].try_into().ok()?),
            reserved: u32::from_le_bytes(buf[220..224].try_into().ok()?),
        })
    }
}

/// `/dev/klp` ioctl payload for `KLP_IOC_APPLY`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KlpIocApply {
    pub elf_ptr: *const u8,
    pub elf_len: usize,
    pub sig_ptr: *const u8,
    pub sig_len: usize,
    pub timeout_ms: u32,
    pub flags: u32,
}

/// `/dev/klp` ioctl payload for `KLP_IOC_REVERT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KlpIocRevert {
    pub name: [u8; KLP_PATCH_NAME_MAX],
    pub timeout_ms: u32,
    pub flags: u32,
}

/// `/dev/klp` ioctl payload for `KLP_IOC_STATUS`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KlpIocStatus {
    pub min_epoch: u64,
    pub active_epoch: u64,
    pub active_count: u32,
    pub transitions_ok: u32,
    pub transitions_timeout: u32,
    pub require_sig: u32,
    pub verifier_registered: u32,
    pub active_name: [u8; KLP_PATCH_NAME_MAX],
}

impl Default for KlpIocStatus {
    fn default() -> Self {
        // SAFETY: `KlpIocStatus` is a C POD struct of integer fields and a byte array;
        // zero-initializing it zeroes all fields and the 4-byte trailing padding.
        unsafe { std::mem::zeroed() }
    }
}

// `_IOW('K', 1, struct klp_ioc_apply)` on 64-bit FreeBSD.
pub const KLP_IOC_APPLY: libc::c_ulong = 0x8028_4b01;
// `_IOW('K', 2, struct klp_ioc_revert)` on 64-bit FreeBSD.
pub const KLP_IOC_REVERT: libc::c_ulong = 0x8048_4b02;
// `_IOR('K', 3, struct klp_ioc_status)` on 64-bit FreeBSD.
pub const KLP_IOC_STATUS: libc::c_ulong = 0x4068_4b03;

const _: () = {
    assert!(size_of::<KlpFuncDesc>() == 240);
    assert!(align_of::<KlpFuncDesc>() == 8);
    assert!(size_of::<KlpRelocDesc>() == 224);
    assert!(align_of::<KlpRelocDesc>() == 8);
    assert!(size_of::<KlpIocRevert>() == 72);
    assert!(size_of::<KlpIocStatus>() == 104);
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<KlpIocApply>() == 40);
};

// Signed envelope constants (`atrium-klp-sig/1`).
pub const KLP_SIG_MAGIC: &[u8; 16] = b"atrium-klp-sig/1";
pub const KLP_SIG_VERSION: u32 = 1;
pub const KLP_SIG_KIND_KLP: u32 = 1;
pub const KLP_SIG_KIND_KMOD: u32 = 2;
pub const KLP_SIG_DOMAIN_SEP: &[u8; 17] = b"atrium-klp-sig/1\0";
pub const KLP_SIG_ENVELOPE_SIZE: usize = 320;
pub const KLP_SIG_SIGNED_PREFIX_LEN: usize = 238;
pub const KLP_SIG_MAX_DER_LEN: usize = 80;
pub const KLP_SIG_MAX_KEY_ID_LEN: usize = 64;
pub const KLP_SIG_MAX_TARGET_NAME_LEN: usize = 64;
pub const KLP_SIG_MAX_BUILD_ID_LEN: usize = 32;

/// Copy a NUL-terminated UTF-8/ASCII identifier into a fixed-size zero-padded buffer.
pub fn copy_cstr_padded<const N: usize>(s: &str) -> Result<[u8; N], String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() >= N {
        return Err(format!(
            "string '{s}' length {} out of range (1..{})",
            bytes.len(),
            N
        ));
    }
    if bytes.contains(&0) {
        return Err(format!("string '{s}' contains interior NUL"));
    }
    let mut out = [0u8; N];
    out[..bytes.len()].copy_from_slice(bytes);
    Ok(out)
}

/// Read a NUL-terminated string from a fixed-size buffer.
pub fn read_cstr(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}
