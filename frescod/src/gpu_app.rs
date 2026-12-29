//! The app GPU channel, broker side (F6 G2, docs/spec/gpu-app-path-f6.md;
//! protocol in `fresco_split::gpu`).
//!
//! An app that brings its own shaders connects to `FRESCOD_GPU_SOCK`.
//! Reaching that socket is the grant (the TCB mounts it only into jails
//! whose manifest has `gpu.access`), and each peer uid may hold at most
//! [`MAX_PER_UID`] contexts. Each connection is one GPU context: a VM of its
//! own on frescod's device fd, served by its own thread, so an app waiting
//! on its GPU work holds up nothing but itself. The app never holds a GPU
//! fd and never writes a packet: `atrium_gpu_app::session` checks what it
//! sends and builds the command stream, behind an architecture interface so
//! another GPU slots in without touching this file's protocol handling.
//!
//! A record that is refused ends the connection after a `REFUSED`; work
//! that is lost (hang, fault) ends it after a `LOST`, and the VM goes with
//! it. Replies go out with `send_now`: an app that stops reading is dropped,
//! never waited on.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Mutex;

use atrium_gpu::amd::Gpu;
use atrium_gpu_app::session::{amd::AmdBackend, Arch, Error, Rdna4, Session};
use atrium_gpu_app::{limits, CODE_HEADER_SIZE, OP_RECORD};
use fresco_split::chan::{Chan, Raw, Shm};
use fresco_split::gpu::{reason, GpuMsg};

use crate::split::Bucket;

/// Contexts one peer uid may hold at once.
pub const MAX_PER_UID: usize = 4;
/// Contexts frescod serves at once.
pub const MAX_CONTEXTS: usize = 32;
/// When this few contexts are left, a uid may hold only one, so a handful
/// of colluding apps cannot take every context (as socket_server does for
/// client ids).
const TAIL: usize = 8;
/// Staging memory frescod holds for all contexts together. Each buffer's
/// staging slot is frescod's own shared memory, so this bounds what apps
/// can make frescod commit.
const MAX_STAGING: u64 = 1 << 30;
/// Bytes copied between staging and a buffer at a time.
const CHUNK: usize = 1 << 20;
/// Records per second one context may send (it waits past that).
const RECORDS_PER_S: f64 = 2000.0;
const RECORD_BURST: f64 = 256.0;
/// Longest wait on one submit. The driver's watchdog (`hang_ms`, 5 s by
/// default) fails hung work well before this.
const WAIT_MS: u32 = 30_000;

const UPLOAD_BYTES: usize = CODE_HEADER_SIZE + limits::MAX_CODE_BYTES as usize;
const WORK_BYTES: usize = limits::MAX_RECORDS * OP_RECORD;

// The protocol's limits are the session's.
const _: () = assert!(fresco_split::gpu::MAX_CODES == atrium_gpu_app::session::MAX_CODES);
const _: () = assert!(fresco_split::gpu::MAX_BUFFERS == atrium_gpu_app::session::MAX_BUFFERS);
const _: () = assert!(fresco_split::gpu::MAX_BUFFER_BYTES as u64 == atrium_gpu_app::session::MAX_BUFFER_BYTES);

static CONTEXTS: Mutex<Option<HashMap<u32, usize>>> = Mutex::new(None);

/// Mint a per-caller-UID GPU client descriptor from `atrium-gpu-brokerd`
/// (`OP_MINT_F6_CLIENT`; `frescod` has no raw `/dev/atrium-gpu0` in its jail).
fn mint_client_device(uid: u32) -> Option<Gpu> {
    match crate::broker_client::mint_f6_client(uid) {
        Ok(g) => Some(g),
        Err(e) => {
            eprintln!("frescod: GPU channel: broker mint for uid {uid} failed ({e}); refusing context");
            None
        }
    }
}

static STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A buffer's staging slot, counted against [`MAX_STAGING`] while it lives.
/// `Shm::create` seals it against shrinking and growing (and further
/// seals), so the app holding the fd cannot truncate it under frescod.
struct Staging(Shm);

impl Staging {
    fn create(bytes: usize) -> Result<Staging, Error> {
        use std::sync::atomic::Ordering::SeqCst;
        let b = bytes as u64;
        if STAGING.fetch_add(b, SeqCst) + b > MAX_STAGING {
            STAGING.fetch_sub(b, SeqCst);
            return Err(Error::Limit("frescod staging memory"));
        }
        Shm::create(bytes).map(Staging).map_err(|e| {
            STAGING.fetch_sub(b, SeqCst);
            Error::Device(e)
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        STAGING.fetch_sub(self.0.len() as u64, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A context slot for `uid`, released on drop.
struct Slot(u32);

impl Slot {
    fn take(uid: u32) -> Option<Slot> {
        let mut g = CONTEXTS.lock().unwrap();
        let m = g.get_or_insert_with(HashMap::new);
        let total: usize = m.values().sum();
        let limit = if MAX_CONTEXTS - total.min(MAX_CONTEXTS) <= TAIL { 1 } else { MAX_PER_UID };
        let mine = m.entry(uid).or_insert(0);
        if *mine >= limit || total >= MAX_CONTEXTS {
            return None;
        }
        *mine += 1;
        crate::game_mode::note_f6_open(uid);
        Some(Slot(uid))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        crate::game_mode::note_f6_close(self.0);
        if let Some(m) = CONTEXTS.lock().unwrap().as_mut() {
            if let Some(n) = m.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    m.remove(&self.0);
                }
            }
        }
    }
}

/// Serve the GPU socket at `path`.
pub fn serve(path: &std::path::Path) -> io::Result<()> {
    let l = fresco_split::chan::listen(path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666));
    }
    let accounting = std::env::var_os("ATRIUM_F6_ACCOUNTING").as_deref() == Some(std::ffi::OsStr::new("1"));
    eprintln!("frescod: GPU channel on {}", path.display());
    std::thread::Builder::new().name("frescod-gpu-accept".into()).spawn(move || {
        let mut next = 0u64;
        loop {
            match fresco_split::chan::accept(&l) {
                Ok((c, uid)) => {
                    next += 1;
                    let conn = next;
                    // Admit before spawning: a connect flood costs a
                    // refusal each, not a thread each.
                    let Some(slot) = Slot::take(uid) else {
                        refuse(&c, reason::LIMIT, 0);
                        log::info!("frescod: GPU context {conn} (uid {uid}): at the context cap");
                        continue;
                    };
                    let _ = std::thread::Builder::new().name(format!("frescod-gpu-{conn}")).spawn(move || {
                        let _slot = slot;
                        let why = context(&c, conn, uid, accounting);
                        if accounting {
                            let _ = writeln!(io::stderr().lock(), "F6 ended context={conn} peer_uid={uid} reason={why}");
                        }
                        log::info!("frescod: GPU context {conn} (uid {uid}): {why}");
                    });
                }
                Err(e) => {
                    eprintln!("frescod: GPU accept: {e}");
                    return;
                }
            }
        }
    })?;
    Ok(())
}

fn refuse(c: &Chan, why: u32, detail: u32) {
    let _ = c.send_now_raw(&GpuMsg::Refused { reason: why, detail }.encode(), &[]);
}

/// The reason code and detail an error is refused with.
fn refusal(e: &Error) -> (u32, u32) {
    match e {
        Error::Code(_) => (reason::CODE, 0),
        Error::Work(r) => (reason::WORK, work_index(r)),
        Error::Limit(_) => (reason::LIMIT, 0),
        Error::Id(id) => (reason::ID, *id),
        Error::Range => (reason::RANGE, 0),
        Error::Device(_) | Error::Lost(_) => (reason::DEVICE, 0),
    }
}

fn work_index(r: &atrium_gpu_app::Refusal) -> u32 {
    use atrium_gpu_app::Refusal as R;
    match *r {
        R::UnknownOp { index, .. }
        | R::RecordPadding { index }
        | R::UnknownCode { index, .. }
        | R::NoCode { index }
        | R::SgprCount { index, .. }
        | R::SgprMismatch { index, .. }
        | R::Groups { index } => index as u32,
        _ => 0,
    }
}

/// One context; returns why it ended.
fn context(c: &Chan, conn: u64, uid: u32, accounting: bool) -> String {
    let Some(gpu) = mint_client_device(uid) else {
        refuse(c, reason::DEVICE, 0);
        return "no GPU".into();
    };
    // The architecture comes from the driver's CAP_ISA, never the vendor
    // string. Only RDNA4 has an app-path Arch so far; another family gets
    // its own `Arch` and a match arm here.
    match gpu.caps().map(|c| c.isa_family) {
        Ok(f) if f == Rdna4::ID => {}
        other => {
            refuse(c, reason::DEVICE, 0);
            return format!("no app-path architecture for this GPU (ISA family {other:?})");
        }
    }
    let session = AmdBackend::new(&gpu, WAIT_MS).and_then(|backend| {
        let vm_fd = backend.vm_fd();
        Ok((Session::<Rdna4, _>::new(backend)?, vm_fd))
    });
    let (mut s, vm_fd) = match session {
        Ok(s) => s,
        Err(e) => {
            refuse(c, reason::DEVICE, 0);
            return format!("VM: {e}");
        }
    };
    struct GpuCtxGuard(u64);
    impl Drop for GpuCtxGuard {
        fn drop(&mut self) {
            crate::game_mode::unregister_gpu_context(self.0);
        }
    }
    let _gpu_ctx_guard = GpuCtxGuard(crate::game_mode::register_gpu_context(uid, vm_fd, None, 0));
    let (upload, work) = match (Shm::create(UPLOAD_BYTES), Shm::create(WORK_BYTES)) {
        (Ok(u), Ok(w)) => (u, w),
        _ => {
            refuse(c, reason::DEVICE, 0);
            return "slots".into();
        }
    };
    let hello = GpuMsg::Hello { arch: Rdna4::ID, upload_bytes: UPLOAD_BYTES as u32, work_bytes: WORK_BYTES as u32 };
    if let Err(e) = c.send_now_raw(&hello.encode(), &[upload.fd(), work.fd()]) {
        return e.to_string();
    }
    if accounting {
        let _ = writeln!(io::stderr().lock(), "F6 opened context={conn} peer_uid={uid} vm_fd={vm_fd} charged_bytes={}", s.charged_bytes());
    }
    let mut staging: HashMap<u32, Staging> = HashMap::new();
    let mut rate = Bucket::new(RECORDS_PER_S, RECORD_BURST);
    loop {
        let m = match c.recv_raw() {
            Ok(Raw::Rec(rec, fds)) if fds.is_empty() => match GpuMsg::decode(&rec) {
                Ok(m) if m.from_app() => m,
                Ok(_) => {
                    refuse(c, reason::MALFORMED, 0);
                    return "sent a broker's record".into();
                }
                Err(e) => {
                    refuse(c, reason::MALFORMED, 0);
                    return format!("refused a record: {}", e.0);
                }
            },
            Ok(Raw::Rec(..)) => {
                refuse(c, reason::MALFORMED, 0);
                return "a record with fds".into();
            }
            Ok(Raw::Refused(e)) => {
                refuse(c, reason::MALFORMED, 0);
                return format!("refused a record: {}", e.0);
            }
            Ok(Raw::Eof) => return "closed".into(),
            Err(e) => return e.to_string(),
        };
        rate.take();
        let fence = match m {
            GpuMsg::Submit { fence, .. } | GpuMsg::Render { fence, .. } => {
                crate::game_mode::note_f6_submit(uid);
                fence
            }
            _ => 0,
        };
        let (reply, fd) = match serve_one(&mut s, &upload, &work, &mut staging, m) {
            Ok(r) => r,
            Err(Error::Lost(e)) => {
                let errno = e.raw_os_error().unwrap_or(libc::EIO) as u32;
                let _ = c.send_now_raw(&GpuMsg::Lost { fence, errno }.encode(), &[]);
                return format!("work lost: {e}");
            }
            Err(e) => {
                let (why, detail) = refusal(&e);
                refuse(c, why, detail);
                return format!("refused: {e:?}");
            }
        };
        if let Some(reply) = reply {
            // serve_one returns Done only after the device's matching timeline wait.
            if let (true, GpuMsg::Done { fence }) = (accounting, &reply) {
                let _ = writeln!(io::stderr().lock(), "F6 completed context={conn} peer_uid={uid} vm_fd={vm_fd} fence={fence} charged_bytes={}", s.charged_bytes());
            }
            let fds: Vec<_> = fd.into_iter().collect();
            if c.send_now_raw(&reply.encode(), &fds).is_err() {
                return "stopped reading".into();
            }
        }
    }
}

type Ctx<'a> = Session<Rdna4, AmdBackend<'a>>;

/// `bytes` at `offset` of a slot of `len`, or a range error.
fn span(len: usize, offset: u32, bytes: u32) -> Result<std::ops::Range<usize>, Error> {
    let (o, n) = (offset as usize, bytes as usize);
    match o.checked_add(n) {
        Some(end) if end <= len => Ok(o..end),
        _ => Err(Error::Range),
    }
}

/// Serve one request: the reply, if it has one, and the fd it carries.
fn serve_one(
    s: &mut Ctx<'_>,
    upload: &Shm,
    work: &Shm,
    staging: &mut HashMap<u32, Staging>,
    m: GpuMsg,
) -> Result<(Option<GpuMsg>, Option<std::os::fd::RawFd>), Error> {
    Ok(match m {
        GpuMsg::GraphicsVaryingPipeline {id} => {
            s.create_graphics_varying_pipeline(id)?;
            (Some(GpuMsg::GraphicsReady{id}),None)
        }
        GpuMsg::GraphicsPipeline {id,rgba} => {
            s.create_graphics_pipeline(id,rgba)?;
            (Some(GpuMsg::GraphicsReady{id}),None)
        }
        GpuMsg::GraphicsTarget {id,width,height} => {
            s.create_graphics_target(id,width,height)?;
            (Some(GpuMsg::GraphicsReady{id}),None)
        }
        GpuMsg::FreeGraphicsPipeline{id} => {s.free_graphics_pipeline(id)?;(None,None)}
        GpuMsg::FreeGraphicsTarget{id} => {s.free_graphics_target(id)?;(None,None)}
        GpuMsg::Render{fence,bytes} => {
            use fresco_split::gpu::GraphicsDraw;
            let copied: [u8;GraphicsDraw::BYTES]=work.as_slice().get(span(work.len(),0,bytes)?)
                .and_then(|s|s.try_into().ok()).ok_or(Error::Range)?;
            let draw=GraphicsDraw::decode(&copied).map_err(|_|Error::Range)?;
            s.render(draw.pipeline,draw.target,(draw.vertex_buffer,draw.vertex_offset),
                (draw.first_vertex,draw.vertex_count),(draw.readback_buffer,draw.readback_offset),draw.clear_rgba)?;
            (Some(GpuMsg::Done{fence}),None)
        }
        GpuMsg::Code { id, bytes } => {
            // Copied out once: the app may be rewriting the slot.
            let code = upload.as_slice()[span(upload.len(), 0, bytes)?].to_vec();
            s.load_code(id, &code)?;
            (Some(GpuMsg::CodeOk { id }), None)
        }
        GpuMsg::Buffer { id, bytes } => {
            let va = s.create_buffer(id, bytes as u64)?;
            match Staging::create(bytes as usize) {
                Ok(st) => {
                    let fd = st.0.fd();
                    staging.insert(id, st);
                    (Some(GpuMsg::BufferOk { id, va, bytes }), Some(fd))
                }
                Err(e) => {
                    let _ = s.free_buffer(id);
                    return Err(e);
                }
            }
        }
        GpuMsg::Free { id } => {
            s.free_buffer(id)?;
            staging.remove(&id);
            (None, None)
        }
        GpuMsg::Write { id, offset, bytes } => {
            // In chunks, through one CHUNK of frescod memory: copied out of
            // the slot first (the app may be rewriting it), then to the BO.
            let st = &staging.get(&id).ok_or(Error::Id(id))?.0;
            let r = span(st.len(), offset, bytes)?;
            let mut buf = vec![0u8; CHUNK.min(r.len())];
            for at in r.clone().step_by(CHUNK) {
                let n = CHUNK.min(r.end - at);
                buf[..n].copy_from_slice(&st.as_slice()[at..at + n]);
                s.write_buffer(id, at as u64, &buf[..n])?;
            }
            (None, None)
        }
        GpuMsg::Read { id, offset, bytes } => {
            let st = &mut staging.get_mut(&id).ok_or(Error::Id(id))?.0;
            let r = span(st.len(), offset, bytes)?;
            let mut buf = vec![0u8; CHUNK.min(r.len())];
            for at in r.clone().step_by(CHUNK) {
                let n = CHUNK.min(r.end - at);
                s.read_buffer(id, at as u64, &mut buf[..n])?;
                st.as_mut_slice()[at..at + n].copy_from_slice(&buf[..n]);
            }
            (Some(GpuMsg::ReadDone { id }), None)
        }
        GpuMsg::Submit { fence, bytes } => {
            let records = work.as_slice()[span(work.len(), 0, bytes)?].to_vec();
            s.submit(&records)?;
            (Some(GpuMsg::Done { fence }), None)
        }
        _ => unreachable!("from_app() checked"),
    })
}
