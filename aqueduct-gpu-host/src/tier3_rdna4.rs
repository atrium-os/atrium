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
mod shader;

use aqueduct_gpu::backends::{BackendId, GpuVendor};
#[cfg(target_os = "freebsd")]
mod device;
#[cfg(target_os = "freebsd")]
pub use device::Rdna4Backend;

/// Navi48 (gfx1201) through Atrium's native GPU service.
pub const BACKEND_ID: BackendId = BackendId::new(GpuVendor::Amd, 0x1201);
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
