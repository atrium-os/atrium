//! Native scalar compute through a single app's Frescod F6 GPU context.
//! Only the device-owning service builds command packets or opens the GPU.
#[cfg(target_os = "freebsd")]
mod f6;
#[cfg(any(target_os = "freebsd", test))]
mod frame;
#[cfg(any(target_os = "freebsd", test))]
mod graphics_frame;
#[cfg(any(target_os = "freebsd", test))]
mod graphics_shader;
#[cfg(any(target_os = "freebsd", test))]
mod retained;
#[cfg(any(target_os = "freebsd", test))]
mod shader;

use aqueduct_gpu::backends::{BackendId, GpuVendor};
pub mod direct;
pub(crate) mod direct_wave_a;
pub(crate) mod isa_cache;
pub(crate) mod target;
#[cfg(target_os = "freebsd")]
mod device;
#[cfg(target_os = "freebsd")]
pub use device::Rdna4Backend;
#[cfg(target_os = "freebsd")]
pub use direct::Rdna4DirectBackend;

/// Navi48 (gfx1201) through Atrium's native GPU service.
pub const BACKEND_ID: BackendId = BackendId::new(GpuVendor::Amd, 0x1201);
/// The Ryzen 7000 iGPU (gfx1036) through the same direct backend.
pub const BACKEND_ID_GFX1036: BackendId = BackendId::new(GpuVendor::Amd, 0x1036);
#[cfg(test)]
mod tests;

// Write has no acknowledgement. The in-order read of the first written byte
// completes the copy before the executor may reuse that staging slot.
#[cfg(any(target_os = "freebsd", test))]
fn ordered_write(id: u32, offset: u32, bytes: u32) -> Option<[fresco_split::gpu::GpuMsg; 2]> {
    use fresco_split::gpu::GpuMsg;
    if bytes == 0 {
        return None;
    }
    Some([
        GpuMsg::Write { id, offset, bytes },
        GpuMsg::Read {
            id,
            offset,
            bytes: 1,
        },
    ])
}

/// The executor's range proof applies only to these reviewed module bytes.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum RetainedStage {
    Integrate,
    Expose,
    PublishColour,
}

impl RetainedStage {
    pub(crate) fn identify(bytes: &[u8]) -> Option<Self> {
        use sha2::{Digest, Sha256};
        if bytes.len() > 16 * 1024 {
            return None;
        }
        match format!("{:x}", Sha256::digest(bytes)).as_str() {
            "90437352a2ce79d308eca8aaf8a4ee91f6f8ae5253b4996b3a3349bfd2def049" => {
                Some(Self::Integrate)
            }
            "5ce5ffaa0fe75bd1e391cc864fa43732ee28d00196bff57176af647d06f81d58" => {
                Some(Self::Expose)
            }
            // Both final stages read the exposure plane and write one output pixel.
            "38da3581b79d07bc500554c0029a67d06e706d023c5c1b7374c1948a66d2bb12"
            | "b4ac42285a19a547980ff141836133551b83867227b02d0132361947eedf3879" => {
                Some(Self::PublishColour)
            }
            _ => None,
        }
    }
}
