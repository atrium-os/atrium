use super::{
    f6,
    frame::{plan, Address, Pipeline, MAX_FRAME},
    shader, BACKEND_ID,
};
use crate::backend::Backend;
use aqueduct_gpu::{backends::BackendId, ids::ResourceId};
use aqueduct_gpu::{payloads::HandshakeResponse, Tier2ComputeStateBlob};
use atrium_gpu_app::OP_RECORD;
use fresco_split::{
    chan::Shm,
    gpu::{GpuMsg, MAX_BUFFERS, MAX_BUFFER_BYTES, MAX_CODES},
};
use std::collections::HashMap;
use std::{
    env,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};
struct Context {
    device: Option<f6::Device>,
    pipelines: HashMap<ResourceId, Pipeline>,
    // F6 code slots live until VM close. Reuse identical code across pipeline lifetimes.
    code: HashMap<Vec<u8>, u32>,
    buffers: HashMap<ResourceId, (u32, Address, Shm)>,
    fence: u32,
}

impl Context {
    // Once a reply fails, the two endpoints may disagree on slot ownership.
    fn io<T>(&mut self, f: impl FnOnce(&mut f6::Device) -> Result<T, String>) -> Result<T, String> {
        let result = f(self.device.as_mut().ok_or("F6 context lost")?);
        if result.is_err() {
            self.device.take();
        }
        result
    }
}

/// One worker connection owns one GPU VM and all its resource handles.
pub struct Rdna4Backend(Mutex<Context>);

impl Rdna4Backend {
    /// Connect to the GPU service mounted in the signed worker's jail.
    pub fn open() -> Result<Self, String> {
        let path = env::var_os("FRESCOD_GPU_SOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/atrium/sockets/fresco-gpu/fresco-gpu.sock".into());
        Self::open_at(&path)
    }

    /// Connect to an explicitly provisioned F6 service.
    pub fn open_at(path: &Path) -> Result<Self, String> {
        Ok(Self(Mutex::new(Context {
            device: Some(f6::Device::open(path)?),
            pipelines: HashMap::new(),
            code: HashMap::new(),
            buffers: HashMap::new(),
            fence: 0,
        })))
    }
    fn context(&self) -> Result<MutexGuard<'_, Context>, String> {
        let ctx = self.0.lock().map_err(|_| "native GPU worker poisoned")?;
        if ctx.device.is_none() {
            return Err("F6 context lost".into());
        }
        Ok(ctx)
    }
}

impl Backend for Rdna4Backend {
    fn identity(&self) -> BackendId {
        BACKEND_ID
    }
    fn caps(&self) -> u64 {
        HandshakeResponse::CAPS_COMPUTE
            | HandshakeResponse::CAPS_SPIRV_UPLOAD
            | HandshakeResponse::CAPS_CHECKED_COMPUTE
    }
    fn max_frame_bytes(&self) -> u32 {
        MAX_FRAME
    }
    fn max_fences_inflight(&self) -> u32 {
        1
    }
    // This backend uses the inline buffer protocol; it exports no memory token.
    fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
        [0; 32]
    }
    fn register_compute_pipeline(
        &self,
        id: ResourceId,
        source: &[u8],
        state: &Tier2ComputeStateBlob,
    ) -> Result<(), String> {
        let mut ctx = self.context()?;
        if ctx.pipelines.len() >= MAX_CODES as usize || ctx.pipelines.contains_key(&id) {
            return Err("native pipeline id or quota".into());
        }
        let kernel = shader::compile(source, state)?;
        let slot = if let Some(slot) = ctx.code.get(&kernel.code) {
            *slot
        } else {
            let slot = u32::try_from(ctx.code.len()).map_err(|_| "native code quota")?;
            if slot >= MAX_CODES {
                return Err("native VM distinct-code quota".into());
            }
            ctx.io(|d| d.load(slot, &kernel.code))?;
            ctx.code.insert(kernel.code, slot);
            slot
        };
        ctx.pipelines.insert(
            id,
            Pipeline {
                code: slot,
                end_byte: kernel.end_byte,
            },
        );
        Ok(())
    }
    fn pipeline_destroyed(&self, id: ResourceId) {
        if let Ok(mut ctx) = self.context() {
            ctx.pipelines.remove(&id);
        }
    }
    fn buffer_create_checked(&self, id: ResourceId, size: u64) -> Result<(), String> {
        let mut ctx = self.context()?;
        if size == 0 || size > u64::from(MAX_BUFFER_BYTES) || ctx.buffers.contains_key(&id) {
            return Err("invalid native buffer id or size".into());
        }
        let size = u32::try_from(size).map_err(|_| "native buffer size")?;
        let slot = (0..MAX_BUFFERS)
            .find(|s| ctx.buffers.values().all(|(id, _, _)| id != s))
            .ok_or("native buffer quota")?;
        let (va, shm) = ctx.io(|d| d.buffer(slot, size))?;
        ctx.buffers.insert(id, (slot, Address { va, size }, shm));
        Ok(())
    }
    fn buffer_destroyed(&self, id: ResourceId) {
        if let Ok(mut ctx) = self.context() {
            if let Some((slot, _, _)) = ctx.buffers.remove(&id) {
                if let Err(e) = ctx.io(|d| d.send(GpuMsg::Free { id: slot })) {
                    log::warn!("{e}");
                }
            }
        }
    }
    fn buffer_write_bytes(&self, id: ResourceId, offset: u64, data: &[u8]) -> Result<(), String> {
        let mut ctx = self.context()?;
        let (slot, _, shm) = ctx.buffers.get_mut(&id).ok_or("unknown native buffer")?;
        let range = span(offset, data.len(), shm.len())?;
        shm.as_mut_slice()[range].copy_from_slice(data);
        let slot = *slot;
        let offset = u32::try_from(offset).map_err(|_| "native offset")?;
        let bytes = u32::try_from(data.len()).map_err(|_| "native length")?;
        ctx.io(|d| d.write(slot, offset, bytes))
    }
    fn buffer_read_bytes(&self, id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
        // The postcard reply adds a vector length and the diagnostic option tag.
        if size > u64::from(aqueduct::MAX_PAYLOAD - 6) {
            return Err("native read exceeds wire response limit".into());
        }
        let mut ctx = self.context()?;
        let (slot, _, shm) = ctx.buffers.get(&id).ok_or("unknown native buffer")?;
        let range = span(
            offset,
            usize::try_from(size).map_err(|_| "native length")?,
            shm.len(),
        )?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let slot = *slot;
        let offset = u32::try_from(offset).map_err(|_| "native offset")?;
        let bytes = u32::try_from(size).map_err(|_| "native length")?;
        ctx.io(|d| d.read(slot, offset, bytes))?;
        Ok(ctx
            .buffers
            .get(&id)
            .ok_or("lost native buffer")?
            .2
            .as_slice()[range]
            .to_vec())
    }
    fn submit_frame_checked(&self, _: ResourceId, _: u64, commands: &[u8]) -> Result<bool, String> {
        let mut ctx = self.context()?;
        let records = plan(commands, &ctx.pipelines, |id| {
            ctx.buffers.get(&id).map(|b| b.1)
        })?;
        let fence = ctx.fence.checked_add(1).ok_or("F6 fence space exhausted")?;
        ctx.io(|d| d.submit(fence, &records))?;
        ctx.fence = fence;
        log::info!(
            "rdna4: completed F6 compute fence={fence} dispatches={}",
            records.len() / (3 * OP_RECORD)
        );
        Ok(true)
    }
    fn submit_frame(&self, fence: ResourceId, timeline: u64, commands: &[u8]) -> bool {
        self.submit_frame_checked(fence, timeline, commands)
            .unwrap_or(false)
    }
    fn present(&self, _: ResourceId, _: u64, _: u64) {
        log::warn!("unsupported native compute present");
    }
}

fn span(offset: u64, len: usize, total: usize) -> Result<std::ops::Range<usize>, String> {
    let start = usize::try_from(offset).map_err(|_| "native offset")?;
    let end = start
        .checked_add(len)
        .filter(|v| *v <= total)
        .ok_or("native buffer range")?;
    Ok(start..end)
}
