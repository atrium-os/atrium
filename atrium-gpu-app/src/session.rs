//! One app's GPU context, broker side (F6 G2).
//!
//! A [`Session`] holds what the broker keeps for one app connection: the
//! app's code objects and buffers in a VM of the app's own, and a command
//! ring only the broker writes. It is written against two interfaces, so no
//! one GPU is hard-wired into the app path:
//!
//! - [`Arch`]: how one GPU architecture checks an app's code object and
//!   turns the closed record set into its command stream. [`Rdna4`] is the
//!   one implemented; another architecture (RDNA3, Intel Xe) adds its own
//!   code header and builder behind the same trait, and the channel, the
//!   records and this session stay as they are.
//! - [`Backend`]: the driver underneath (a VM, buffers in it, submit and
//!   wait). [`amd::AmdBackend`] drives atrium-gpu-amd; tests use memory.
//!
//! Every limit here is per context; the broker also caps contexts per peer.

use std::collections::HashMap;
use std::io;

use atrium_rdna4_cmd::Scratch;

use crate::{CodeBinding, CodeHeader, Refusal, ARCH_RDNA4};

/// Most code objects one context may hold.
pub const MAX_CODES: u32 = 64;
/// Most buffers one context may hold.
pub const MAX_BUFFERS: u32 = 256;
/// Largest single buffer.
pub const MAX_BUFFER_BYTES: u64 = 64 << 20;
/// Most buffer bytes (code, scratch and buffers) one context may hold.
pub const MAX_CONTEXT_BYTES: u64 = 256 << 20;
/// The broker's command ring for one context.
pub const RING_BYTES: u64 = 64 << 10;

const PAGE: u64 = 4096;

/// A code object placed in the app's VM.
#[derive(Debug, Clone, Copy)]
pub struct Placed<C> {
    /// What the architecture checked.
    pub code: C,
    /// GPU VA of the machine code.
    pub va: u64,
    /// GPU VA of the scratch the broker gave it, if it asked for any.
    pub scratch_va: Option<u64>,
}

/// One GPU architecture's half of the app path.
pub trait Arch {
    /// The id `HELLO` reports and code headers carry.
    const ID: u32;
    /// A checked code header.
    type Code: Copy;
    /// Check a code object (header and machine code) against the hardware's
    /// limits; return what was checked and the machine code.
    fn check_code(slot: &[u8]) -> Result<(Self::Code, &[u8]), Refusal>;
    /// Scratch bytes the code needs in the VM (0: none).
    fn scratch_bytes(code: &Self::Code) -> u64;
    /// The command stream for `records`, every packet written here from
    /// checked values, ending with an end-of-pipe that writes `fence_va`
    /// in the form supported by the device.
    fn build(records: &[u8], code: &dyn Fn(u32) -> Option<Placed<Self::Code>>, fence_va: u64, is_gpusim: bool) -> Result<Vec<u8>, Refusal>;
}

/// AMD RDNA4 (GFX12): [`CodeHeader`], [`crate::build`] and PM4.
pub struct Rdna4;

/// Wave slots in a scratch ring the broker gives a code object.
const SCRATCH_WAVES: u32 = 64;

impl Arch for Rdna4 {
    const ID: u32 = ARCH_RDNA4;
    type Code = CodeHeader;

    fn check_code(slot: &[u8]) -> Result<(CodeHeader, &[u8]), Refusal> {
        CodeHeader::parse(slot)
    }

    fn scratch_bytes(h: &CodeHeader) -> u64 {
        if h.scratch_dwords == 0 {
            0
        } else {
            Scratch::wave_bytes(h.scratch_dwords, h.lanes()) as u64 * SCRATCH_WAVES as u64
        }
    }

    fn build(records: &[u8], code: &dyn Fn(u32) -> Option<Placed<CodeHeader>>, fence_va: u64, is_gpusim: bool) -> Result<Vec<u8>, Refusal> {
        let mut blob = crate::build(records, &|id| {
            code(id).map(|p| CodeBinding {
                header: p.code,
                va: p.va,
                scratch: p.scratch_va.map(|va| Scratch {
                    va,
                    wave_bytes: Scratch::wave_bytes(p.code.scratch_dwords, p.code.lanes()),
                    waves: SCRATCH_WAVES,
                }),
            })
        })?;
        blob.finish_compute(fence_va, is_gpusim);
        Ok(blob.bytes())
    }
}

#[cfg(feature = "graphics")]
pub mod graphics;

/// The driver under a session: one VM, buffers in it, submit and wait.
pub trait Backend {
    /// A buffer bound in the VM.
    type Buf;
    /// Whether this VM is backed by the Atrium GPU simulator.
    fn is_gpusim(&self) -> bool;
    /// A buffer of `bytes` in the VM; `gpu_readonly` maps it so a GPU store
    /// to it faults (the CPU side still fills it). Read-only buffers here are
    /// code and rings, so the device backend also binds them executable
    /// (GPU W^X, on by default on silicon).
    fn alloc(&mut self, bytes: u64, gpu_readonly: bool) -> io::Result<Self::Buf>;
    /// The buffer's GPU VA in the VM.
    fn va(&self, b: &Self::Buf) -> u64;
    /// CPU write into the buffer.
    fn write(&mut self, b: &Self::Buf, offset: u64, data: &[u8]) -> io::Result<()>;
    /// CPU read from the buffer.
    fn read(&mut self, b: &Self::Buf, offset: u64, out: &mut [u8]) -> io::Result<()>;
    /// Run the first `dwords` of `ring` and wait for its end of pipe. An
    /// error means the work was lost (hang, fault, reset).
    fn run(&mut self, ring: &Self::Buf, dwords: u32) -> io::Result<()>;
}

/// Why a session refused or failed a request.
#[derive(Debug)]
pub enum Error {
    /// The code object.
    Code(Refusal),
    /// The work records.
    Work(Refusal),
    /// Over a per-context limit.
    Limit(&'static str),
    /// An id that is not this context's, or one already in use.
    Id(u32),
    /// An offset or length outside the buffer.
    Range,
    /// The driver refused (out of memory, no device).
    Device(io::Error),
    /// Work was lost; the context is unusable from here on.
    Lost(io::Error),
}

struct Code<A: Arch, B: Backend> {
    placed: Placed<A::Code>,
    bytes: u64,
    _code: B::Buf,
    _scratch: Option<B::Buf>,
}

struct Buffer<B: Backend> {
    buf: B::Buf,
    bytes: u64,
}

/// One app's GPU context.
pub struct Session<A: Arch, B: Backend> {
    be: B,
    ring: B::Buf,
    fence: B::Buf,
    codes: HashMap<u32, Code<A, B>>,
    bufs: HashMap<u32, Buffer<B>>,
    bytes: u64,
    lost: bool,
    #[cfg(feature = "graphics")]
    graphics: graphics::Resources<B::Buf>,
}

fn pages(bytes: u64) -> u64 {
    bytes.div_ceil(PAGE).max(1) * PAGE
}

impl<A: Arch, B: Backend> Session<A, B> {
    /// A context over `be` (a fresh VM). The ring is read-only to the GPU:
    /// the app's own dispatches cannot rewrite the packets after theirs.
    pub fn new(mut be: B) -> io::Result<Self> {
        let ring = be.alloc(RING_BYTES, true)?;
        let fence = be.alloc(PAGE, false)?;
        Ok(Session {
            be,
            ring,
            fence,
            codes: HashMap::new(),
            bufs: HashMap::new(),
            bytes: 0,
            lost: false,
            #[cfg(feature = "graphics")]
            graphics: graphics::Resources::default(),
        })
    }

    /// Page-rounded bytes admitted against this session's resource limit.
    /// The fixed broker submission ring and fence are outside this allowance.
    pub fn charged_bytes(&self) -> u64 { self.bytes }

    fn charge(&self, bytes: u64) -> Result<(), Error> {
        if self.bytes + bytes > MAX_CONTEXT_BYTES {
            Err(Error::Limit("context memory"))
        } else {
            Ok(())
        }
    }

    /// Check `slot` and load it as code object `id`, read-only in the VM.
    pub fn load_code(&mut self, id: u32, slot: &[u8]) -> Result<(), Error> {
        if id >= MAX_CODES || self.codes.contains_key(&id) {
            return Err(Error::Id(id));
        }
        let (code, machine) = A::check_code(slot).map_err(Error::Code)?;
        let scratch = A::scratch_bytes(&code);
        let bytes = pages(machine.len() as u64) + if scratch > 0 { pages(scratch) } else { 0 };
        self.charge(bytes)?;
        let buf = self.be.alloc(pages(machine.len() as u64), true).map_err(Error::Device)?;
        self.be.write(&buf, 0, machine).map_err(Error::Device)?;
        let sbuf = if scratch > 0 { Some(self.be.alloc(pages(scratch), false).map_err(Error::Device)?) } else { None };
        let placed = Placed { code, va: self.be.va(&buf), scratch_va: sbuf.as_ref().map(|s| self.be.va(s)) };
        self.bytes += bytes;
        self.codes.insert(id, Code { placed, bytes, _code: buf, _scratch: sbuf });
        Ok(())
    }

    /// Drop code object `id`. No work is in flight when the broker serves a
    /// request (submits are waited on), and the driver defers the free.
    pub fn free_code(&mut self, id: u32) -> Result<(), Error> {
        let c = self.codes.remove(&id).ok_or(Error::Id(id))?;
        self.bytes -= c.bytes;
        Ok(())
    }

    /// Make buffer `id` of `bytes` and return its VA in the app's VM.
    pub fn create_buffer(&mut self, id: u32, bytes: u64) -> Result<u64, Error> {
        if id >= MAX_BUFFERS || self.bufs.contains_key(&id) {
            return Err(Error::Id(id));
        }
        if bytes == 0 || bytes > MAX_BUFFER_BYTES {
            return Err(Error::Limit("buffer size"));
        }
        let size = pages(bytes);
        self.charge(size)?;
        let buf = self.be.alloc(size, false).map_err(Error::Device)?;
        let va = self.be.va(&buf);
        self.bytes += size;
        self.bufs.insert(id, Buffer { buf, bytes });
        Ok(va)
    }

    /// Drop buffer `id`.
    pub fn free_buffer(&mut self, id: u32) -> Result<(), Error> {
        let b = self.bufs.remove(&id).ok_or(Error::Id(id))?;
        self.bytes -= pages(b.bytes);
        Ok(())
    }

    fn span(&self, id: u32, offset: u64, len: u64) -> Result<&Buffer<B>, Error> {
        let b = self.bufs.get(&id).ok_or(Error::Id(id))?;
        match offset.checked_add(len) {
            Some(end) if end <= b.bytes => Ok(b),
            _ => Err(Error::Range),
        }
    }

    /// Copy `data` into buffer `id` at `offset`.
    pub fn write_buffer(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.span(id, offset, data.len() as u64)?;
        let b = &self.bufs[&id].buf;
        self.be.write(b, offset, data).map_err(Error::Device)
    }

    /// Copy from buffer `id` at `offset` into `out`.
    pub fn read_buffer(&mut self, id: u32, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        self.span(id, offset, out.len() as u64)?;
        let b = &self.bufs[&id].buf;
        self.be.read(b, offset, out).map_err(Error::Device)
    }

    /// Check `records`, build the command stream into the broker's ring,
    /// run it in the app's VM and wait. After `Lost` every request fails.
    pub fn submit(&mut self, records: &[u8]) -> Result<(), Error> {
        if self.lost {
            return Err(Error::Lost(io::Error::from_raw_os_error(libc_eio())));
        }
        let codes = &self.codes;
        let stream = A::build(records, &|id| codes.get(&id).map(|c| c.placed), self.be.va(&self.fence), self.be.is_gpusim())
            .map_err(Error::Work)?;
        if stream.len() as u64 > RING_BYTES {
            return Err(Error::Limit("command stream larger than the ring"));
        }
        self.be.write(&self.ring, 0, &stream).map_err(Error::Device)?;
        self.be.run(&self.ring, (stream.len() / 4) as u32).map_err(|e| {
            self.lost = true;
            Error::Lost(e)
        })
    }

    /// Whether work was lost (the broker then ends the connection).
    pub fn is_lost(&self) -> bool {
        self.lost
    }
}

const fn libc_eio() -> i32 {
    5
}

/// atrium-gpu-amd as a [`Backend`].
#[cfg(feature = "device")]
pub mod amd {
    use std::{io, os::fd::{AsRawFd, RawFd}};

    use atrium_gpu::amd::{Bo, Gpu, Syncobj, Vm, ENGINE_COMPUTE};

    /// One VM on the broker's device fd, and a syncobj its end-of-pipe
    /// interrupts signal.
    pub struct AmdBackend {
        vm: Vm<'static>,
        so: Syncobj<'static>,
        value: u64,
        timeout_ms: u32,
        is_gpusim: bool,
    }

    impl AmdBackend {
        /// Process-local descriptor for this session's live kernel GPU VM.
        pub fn vm_fd(&self) -> RawFd { self.vm.as_raw_fd() }

        /// A fresh VM on `gpu`. `timeout_ms` bounds a wait; the driver's
        /// watchdog (`isolation.hang_ms`) normally fails hung work first.
        pub fn new(gpu: &'static Gpu, timeout_ms: u32) -> io::Result<Self> {
            Ok(AmdBackend { vm: gpu.create_vm()?, so: gpu.create_syncobj()?, value: 0, timeout_ms, is_gpusim: gpu.is_gpusim() })
        }
    }

    impl AmdBackend {
        fn run_queue(&mut self, ring: &Bo<'static>, dwords: u32, graphics: bool) -> io::Result<()> {
            self.value = self
                .value
                .checked_add(1)
                .ok_or_else(|| io::Error::other("syncobj timeline exhausted"))?;
            // Other contexts can own the shared queue until their watchdog fires.
            for attempt in 0..=4 {
                let point = (&self.so, self.value);
                let result = if graphics {
                    self.vm.submit_graphics(ring, dwords, point)
                } else {
                    self.vm.submit(ring, dwords, ENGINE_COMPUTE, Some(point))
                };
                match result {
                    Err(e) if e.raw_os_error() == Some(libc::EBUSY) && attempt < 4 => continue,
                    result => {
                        result?;
                        break;
                    }
                }
            }
            self.so.wait(self.value, self.timeout_ms)
        }
    }

    impl super::graphics::GraphicsBackend for AmdBackend {
        fn check_graphics(&self) -> io::Result<()> {
            let caps = self.vm.gpu().caps()?;
            if self.is_gpusim || caps.isa_revision != 0x1201 || caps.isa_name != "gfx1201" {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "graphics needs a physical gfx1201",
                ));
            }
            Ok(())
        }
        fn alloc_vram(&mut self, bytes: u64) -> io::Result<Bo<'static>> {
            self.vm.alloc(bytes, atrium_gpu::amd::BO_VRAM)
        }
        fn run_graphics(&mut self, ring: &Bo<'static>, dwords: u32) -> io::Result<()> {
            self.run_queue(ring, dwords, true)
        }
    }

    impl super::Backend for AmdBackend {
        type Buf = Bo<'static>;

        fn is_gpusim(&self) -> bool { self.is_gpusim }

        fn alloc(&mut self, bytes: u64, gpu_readonly: bool) -> io::Result<Bo<'static>> {
            if gpu_readonly { self.vm.alloc_exec(bytes, 0) } else { self.vm.alloc(bytes, 0) }
        }
        fn va(&self, b: &Bo<'static>) -> u64 {
            b.gpu_va()
        }
        fn write(&mut self, b: &Bo<'static>, offset: u64, data: &[u8]) -> io::Result<()> {
            b.write(offset, data)
        }
        fn read(&mut self, b: &Bo<'static>, offset: u64, out: &mut [u8]) -> io::Result<()> {
            b.read(offset, out)
        }
        fn run(&mut self, ring: &Bo<'static>, dwords: u32) -> io::Result<()> {
            self.run_queue(ring, dwords, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{op, record};

    /// Memory standing in for a VM.
    #[derive(Default)]
    struct Mem {
        gpusim: bool,
        next_va: u64,
        bufs: Vec<(u64, bool, Vec<u8>)>,
        runs: Vec<Vec<u8>>,
        fail: bool,
    }

    impl Backend for Mem {
        type Buf = usize;
        fn is_gpusim(&self) -> bool { self.gpusim }
        fn alloc(&mut self, bytes: u64, ro: bool) -> io::Result<usize> {
            self.next_va += 0x10_0000;
            self.bufs.push((self.next_va, ro, vec![0; bytes as usize]));
            Ok(self.bufs.len() - 1)
        }
        fn va(&self, b: &usize) -> u64 {
            self.bufs[*b].0
        }
        fn write(&mut self, b: &usize, off: u64, d: &[u8]) -> io::Result<()> {
            self.bufs[*b].2[off as usize..off as usize + d.len()].copy_from_slice(d);
            Ok(())
        }
        fn read(&mut self, b: &usize, off: u64, o: &mut [u8]) -> io::Result<()> {
            o.copy_from_slice(&self.bufs[*b].2[off as usize..off as usize + o.len()]);
            Ok(())
        }
        fn run(&mut self, ring: &usize, dw: u32) -> io::Result<()> {
            self.runs.push(self.bufs[*ring].2[..dw as usize * 4].to_vec());
            if self.fail { Err(io::Error::from_raw_os_error(5)) } else { Ok(()) }
        }
    }

    #[cfg(feature = "graphics")]
    impl graphics::GraphicsBackend for Mem {
        fn check_graphics(&self) -> io::Result<()> {
            Ok(())
        }
        fn alloc_vram(&mut self, bytes: u64) -> io::Result<usize> {
            self.alloc(bytes, false)
        }
        fn run_graphics(&mut self, ring: &usize, dwords: u32) -> io::Result<()> {
            self.run(ring, dwords)?;
            // A marked device row lets the test distinguish physical pitch
            // from the tightly packed application buffer after completion.
            let target = self
                .bufs
                .iter_mut()
                .find(|(_, _, data)| data.len() == 64 * 64 * 4)
                .unwrap();
            target.2[256..260].copy_from_slice(&[11, 22, 33, 44]);
            Ok(())
        }
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn interpolated_pipeline_requires_all_three_rgba_vertex_records() {
        let mut s: Session<Rdna4, Mem> = Session::new(Mem::default()).unwrap();
        s.create_graphics_varying_pipeline(1).unwrap();
        s.create_graphics_target(2, 8, 8).unwrap();
        s.create_buffer(3, 3 * 28).unwrap();
        s.create_buffer(4, 256).unwrap();
        let clear = [0.0, 0.0, 1.0, 1.0].map(f32::to_bits);
        assert!(s.render(1, 2, (3, 4), (0, 3), (4, 0), clear).is_err());
        assert!(s.be.runs.is_empty());
        s.render(1, 2, (3, 0), (0, 3), (4, 0), clear).unwrap();
        assert_eq!(s.be.runs.len(), 1);
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn graphics_session_validates_then_copies_fenced_rows() {
        let mut s: Session<Rdna4, Mem> = Session::new(Mem::default()).unwrap();
        let red = [1.0, 0.2, 0.2, 1.0].map(f32::to_bits);
        let blue = [0.0, 0.0, 1.0, 1.0].map(f32::to_bits);
        s.create_graphics_pipeline(1, red).unwrap();
        s.create_graphics_target(2, 8, 8).unwrap();
        s.create_buffer(3, 48).unwrap();
        s.create_buffer(4, 268).unwrap();
        s.write_buffer(4, 0, &[0xab; 268]).unwrap();
        assert!(s.render(1, 2, (3, 4), (1, 3), (4, 8), blue).is_err());
        assert!(s.render(1, 2, (3, 0), (1, 3), (4, 16), blue).is_err());
        assert!(s.be.runs.is_empty());
        s.render(1, 2, (3, 0), (1, 3), (4, 8), blue).unwrap();
        assert_eq!(s.be.runs.len(), 1);
        let mut out = [0; 268];
        s.read_buffer(4, 0, &mut out).unwrap();
        assert_eq!(&out[..8], &[0xab; 8]);
        assert_eq!(&out[8..12], &[0, 0, 255, 255]);
        assert_eq!(&out[40..44], &[11, 22, 33, 44]);
        assert_eq!(&out[264..], &[0xab; 4]);
        let retained = s.bytes;
        s.free_graphics_pipeline(1).unwrap();
        s.free_graphics_target(2).unwrap();
        assert_eq!(s.bytes, retained - 2 * PAGE - 64 * 64 * 4);
        assert!(s.render(1, 2, (3, 0), (1, 3), (4, 8), blue).is_err());
    }

    fn code() -> Vec<u8> {
        CodeHeader { code_bytes: 8, vgprs: 4, user_sgprs: 2, lds_bytes: 0, scratch_dwords: 0, threads: [64, 1, 1], wave32: true }
            .encode(&[1, 0, 0, 0, 2, 0, 0, 0])
    }

    fn work(va: u64) -> Vec<u8> {
        [record(op::BIND_CODE, &[0]), record(op::USER_DATA, &[2, va as u32, (va >> 32) as u32]), record(op::DISPATCH, &[1, 1, 1, 0, 0, 0])]
            .concat()
    }

    #[test]
    fn app_submit_emits_the_completion_for_its_device() {
        for is_gpusim in [false, true] {
            let be = Mem { gpusim: is_gpusim, next_va: 1 << 32, ..Mem::default() };
            let mut s: Session<Rdna4, Mem> = Session::new(be).unwrap();
            s.load_code(0, &code()).unwrap();
            let va = s.create_buffer(0, 256).unwrap();
            s.submit(&work(va)).unwrap();

            let fence = s.be.va(&s.fence);
            let (lo, hi) = (fence as u32, (fence >> 32) as u32);
            assert_ne!(hi, 0);
            // Independent expected words from the driver test's emit_eop.
            let expected = if is_gpusim {
                vec![0xc0054902, 0x500, 0x42000000, lo, hi, 1, 0]
            } else {
                vec![0xc0064902, 0x06600514, 0x40000000, lo, hi, 1, 0, 0]
            };
            let words: Vec<_> = s.be.runs[0].chunks_exact(4)
                .map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
            assert!(words.ends_with(&expected), "wrong device completion: {words:x?}");
            let placed = s.codes[&0].placed;
            let core = crate::build(&work(va), &|_| Some(CodeBinding { header: placed.code, va: placed.va, scratch: None })).unwrap();
            assert_eq!(&words[..words.len() - expected.len()], core.dw);

        }
    }

    #[test]
    fn runs_an_apps_work_from_a_read_only_ring() {
        let mut s: Session<Rdna4, Mem> = Session::new(Mem::default()).unwrap();
        s.load_code(0, &code()).unwrap();
        let va = s.create_buffer(3, 256).unwrap();
        s.write_buffer(3, 0, &[7; 16]).unwrap();
        s.submit(&work(va)).unwrap();
        let mut out = [0u8; 16];
        s.read_buffer(3, 0, &mut out).unwrap();
        assert_eq!(out, [7; 16]);
        assert_eq!(s.be.runs.len(), 1);
        // The ring (first alloc) and the code are GPU read-only.
        assert!(s.be.bufs[0].1, "ring read-only");
        assert!(s.be.bufs[2].1, "code read-only");
        assert!(!s.be.bufs[3].1, "buffer writable");
        // The stream is exactly what the builder makes, plus the fence.
        let want = Rdna4::build(&work(va), &|id| s.codes.get(&id).map(|c| c.placed), s.be.va(&s.fence), s.be.is_gpusim()).unwrap();
        assert_eq!(s.be.runs[0], want);
    }

    #[test]
    fn refusals_and_limits() {
        let mut s: Session<Rdna4, Mem> = Session::new(Mem::default()).unwrap();
        let mut bad = code();
        bad[44] = 9;
        assert!(matches!(s.load_code(0, &bad), Err(Error::Code(Refusal::WrongArch(9)))));
        s.load_code(0, &code()).unwrap();
        assert!(matches!(s.load_code(0, &code()), Err(Error::Id(0))));
        assert!(matches!(s.load_code(MAX_CODES, &code()), Err(Error::Id(_))));
        assert!(matches!(s.create_buffer(0, MAX_BUFFER_BYTES + 1), Err(Error::Limit(_))));
        for id in 0..3 {
            s.create_buffer(id, MAX_BUFFER_BYTES).unwrap();
        }
        let mut sibling: Session<Rdna4, Mem> = Session::new(Mem::default()).unwrap();
        sibling.create_buffer(0, 1).unwrap();
        assert_eq!(sibling.charged_bytes(), PAGE);
        assert_eq!(s.charged_bytes(), PAGE + 3 * MAX_BUFFER_BYTES);
        // The code page is charged too, so a fourth full buffer is over.
        assert!(matches!(s.create_buffer(3, MAX_BUFFER_BYTES), Err(Error::Limit("context memory"))));
        s.create_buffer(3, MAX_BUFFER_BYTES - 4096).unwrap();
        assert!(matches!(s.create_buffer(4, 4096), Err(Error::Limit("context memory"))));
        assert_eq!(s.charged_bytes(), MAX_CONTEXT_BYTES);
        assert_eq!(sibling.charged_bytes(), PAGE);
        sibling.free_buffer(0).unwrap();
        assert_eq!(sibling.charged_bytes(), 0);
        assert_eq!(s.charged_bytes(), MAX_CONTEXT_BYTES);
        s.free_buffer(3).unwrap();
        assert_eq!(s.charged_bytes(), PAGE + 3 * MAX_BUFFER_BYTES);
        s.create_buffer(4, 4096).unwrap();
        assert!(matches!(s.write_buffer(4, 4090, &[0; 7]), Err(Error::Range)));
        assert!(matches!(s.write_buffer(4, u64::MAX, &[0; 1]), Err(Error::Range)));
        assert!(matches!(s.read_buffer(9, 0, &mut [0; 1]), Err(Error::Id(9))));
        assert!(matches!(s.submit(&[0; 79]), Err(Error::Work(Refusal::RecordCount(79)))));
        let unknown = [record(op::BIND_CODE, &[5])].concat();
        assert!(matches!(s.submit(&unknown), Err(Error::Work(Refusal::UnknownCode { .. }))));
        assert!(s.be.runs.is_empty(), "nothing refused reached the GPU");
    }

    #[test]
    fn lost_work_ends_the_context() {
        let mut s: Session<Rdna4, Mem> = Session::new(Mem { fail: true, ..Default::default() }).unwrap();
        s.load_code(0, &code()).unwrap();
        let va = s.create_buffer(0, 64).unwrap();
        assert!(matches!(s.submit(&work(va)), Err(Error::Lost(_))));
        assert!(s.is_lost());
        s.be.fail = false;
        assert!(matches!(s.submit(&work(va)), Err(Error::Lost(_))));
        assert_eq!(s.be.runs.len(), 1);
    }
}
