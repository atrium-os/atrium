//! Shared helpers for the tier-2 ICD integration tests.
//!
//! Each tier2_*.rs integration file is a separate test binary
//! (Rust's default for `tests/*.rs`), but `tests/common/mod.rs`
//! is treated as a *module* rather than a separate binary --
//! integration files include it with `mod common;`. This keeps
//! the helpers (EnvLock + SPIR-V builders + ResourceId probes)
//! in one place rather than copy-pasted across four files.

#![allow(dead_code)] // Each test file uses a subset.

use std::path::PathBuf;

pub type VkInstance       = *mut std::ffi::c_void;
pub type VkDevice         = *mut std::ffi::c_void;
pub type VkQueue          = *mut std::ffi::c_void;
pub type VkCommandBuffer  = *mut std::ffi::c_void;
pub type VkPhysicalDevice = *mut std::ffi::c_void;

/// Process-wide serialisation point for the ATRIUM_VK_ICD_SOCKET
/// env var.  Several tests need to set + read it; the global
/// lock prevents parallel cargo workers from clobbering each
/// other's setting.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct EnvLock {
    _g: std::sync::MutexGuard<'static, ()>,
    force_backend_was_set: bool,
}
impl EnvLock {
    pub fn set(sock: &std::path::Path) -> Self {
        let g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("ATRIUM_VK_ICD_SOCKET", sock);
        EnvLock { _g: g, force_backend_was_set: false }
    }

    /// Like `set`, but also pins atrium-spv-compile to a
    /// specific backend via ATRIUM_SPV_FORCE_BACKEND.  The
    /// var is cleared on Drop so the next test starts clean.
    pub fn set_with_force_backend(
        sock: &std::path::Path,
        backend: &str,
    ) -> Self {
        let g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("ATRIUM_VK_ICD_SOCKET", sock);
        std::env::set_var("ATRIUM_SPV_FORCE_BACKEND", backend);
        EnvLock { _g: g, force_backend_was_set: true }
    }
}
impl Drop for EnvLock {
    fn drop(&mut self) {
        if self.force_backend_was_set {
            std::env::remove_var("ATRIUM_SPV_FORCE_BACKEND");
        }
    }
}

pub fn tmp_socket(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("atrium-vk-icd-tier2-{}-{}.sock",
                   std::process::id(), name));
    p
}

/// Find the atrium-spv-compile binary that Tier2Registry
/// spawns to lower SPIR-V.  Located next to our own test
/// binary's target/debug/ tree.
pub fn locate_compile_binary() -> PathBuf {
    if let Some(env_path) = std::env::var_os("ATRIUM_SPV_COMPILE") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("atrium-spv-compile");
        if sibling.exists() {
            return sibling;
        }
    }
    // Sibling crate's own target dir, found from this crate's
    // manifest dir (robust to cargo's build-dir layout).
    let mut p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.push("atrium-spv-compile");
    p.push("target");
    p.push("debug");
    p.push("atrium-spv-compile");
    assert!(p.exists(),
        "atrium-spv-compile not at {} (nor ATRIUM_SPV_COMPILE / sibling exe) -- run \
         `cd atrium-spv-compile && cargo build` first", p.display());
    p
}

mod triangle_shaders;
pub use triangle_shaders::{build_constant_color_fs, build_passthrough_vs};

/// Hand-encode a `VkShaderModuleCreateInfo` per the ICD's
/// vkCreateShaderModule docstring (sType@0, codeSize@24,
/// pCode@32) and call through to make a real shader module.
pub fn make_shader_module(device: VkDevice, spv: &[u8]) -> u64 {
    use atrium_vk_icd::vkCreateShaderModule;
    let mut info = [0u8; 40];
    info[ 0.. 4].copy_from_slice(&16u32.to_le_bytes());
    info[24..32].copy_from_slice(&(spv.len() as u64).to_le_bytes());
    info[32..40].copy_from_slice(&(spv.as_ptr() as u64).to_le_bytes());
    let mut sm: u64 = 0;
    unsafe {
        vkCreateShaderModule(device, info.as_ptr() as *const _,
                             std::ptr::null(), &mut sm);
    }
    assert!(sm != 0, "shader module create failed");
    sm
}
