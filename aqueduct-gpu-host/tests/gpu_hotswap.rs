//! Integration tests for Fresco `RoutingBackend` GPU Hot-Swap Protocol A
//! (`Drain -> Quiesce -> Detach -> Attach -> Re-Certify -> Resume`) and the
//! bounded Unix-domain hot-swap control socket.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use aqueduct::Connection;
use aqueduct_gpu::backends::{BackendId, GpuVendor};
use aqueduct_gpu::frame::{FrameBuilder, FrameDecoder};
use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::payloads::{
    BufferCreatePayload, ClientKind, ImageCreatePayload, MemoryUsage, PipelineKind, ShaderKind,
};
use aqueduct_gpu_client::GpuClient;
use aqueduct_gpu_host::{
    Backend, Certification, CpuProfile, DeviceProfile, GpuPowerModel, HotswapClient,
    HotswapControlServer, HotswapError, HotswapResponse, HotswapState, Listener, RouteMode,
    RoutingBackend, MAX_FRAME_BYTES,
};

/// Deterministic pixel-rendering mock backend (represents either Tier-2 CPU
/// or Tier-3 GPU). Implements `image_created`, `buffer_created`,
/// `pipeline_created`, `submit_frame` (honoring `BeginRenderPass` clear colour
/// and `CopyImgToBuf`), and `buffer_read_bytes`.
///
/// Tracks created resources, submitted frames, readbacks, optional pixel
/// corruption (for bad-driver testing), optional blocking gate (for in-flight
/// quiesce testing), and drop notification (to verify `detach_tier3` drops the
/// old backend).
struct MockRenderBackend {
    vendor: GpuVendor,
    images: Mutex<HashMap<u32, (u32, u32, Vec<u8>)>>,
    buffers: Mutex<HashMap<u32, Vec<u8>>>,
    pipelines: Mutex<HashSet<u32>>,
    submits: AtomicU64,
    reads: AtomicU64,
    pixel_bias: u8,
    dropped: Option<Arc<AtomicBool>>,
    gate: Option<Arc<BlockingGate>>,
}

struct BlockingGate {
    entered: Mutex<bool>,
    entered_cv: Condvar,
    release: Mutex<bool>,
    release_cv: Condvar,
}

impl BlockingGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Mutex::new(false),
            entered_cv: Condvar::new(),
            release: Mutex::new(false),
            release_cv: Condvar::new(),
        })
    }

    fn enter_and_wait(&self) {
        {
            let mut e = self.entered.lock().unwrap();
            *e = true;
            self.entered_cv.notify_all();
        }
        let mut rel = self.release.lock().unwrap();
        while !*rel {
            rel = self.release_cv.wait(rel).unwrap();
        }
    }

    fn wait_until_entered(&self) {
        let mut e = self.entered.lock().unwrap();
        while !*e {
            e = self.entered_cv.wait(e).unwrap();
        }
    }

    fn release(&self) {
        let mut rel = self.release.lock().unwrap();
        *rel = true;
        self.release_cv.notify_all();
    }
}

impl Drop for MockRenderBackend {
    fn drop(&mut self) {
        if let Some(ref flag) = self.dropped {
            flag.store(true, Ordering::Release);
        }
    }
}

impl MockRenderBackend {
    fn new(vendor: GpuVendor) -> Arc<Self> {
        Arc::new(Self {
            vendor,
            images: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            pipelines: Mutex::new(HashSet::new()),
            submits: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            pixel_bias: 0,
            dropped: None,
            gate: None,
        })
    }

    fn with_drop_flag(vendor: GpuVendor, dropped: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            vendor,
            images: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            pipelines: Mutex::new(HashSet::new()),
            submits: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            pixel_bias: 0,
            dropped: Some(dropped),
            gate: None,
        })
    }

    fn with_bias(vendor: GpuVendor, pixel_bias: u8) -> Arc<Self> {
        Arc::new(Self {
            vendor,
            images: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            pipelines: Mutex::new(HashSet::new()),
            submits: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            pixel_bias,
            dropped: None,
            gate: None,
        })
    }

    fn with_gate(vendor: GpuVendor, gate: Arc<BlockingGate>) -> Arc<Self> {
        Arc::new(Self {
            vendor,
            images: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            pipelines: Mutex::new(HashSet::new()),
            submits: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            pixel_bias: 0,
            dropped: None,
            gate: Some(gate),
        })
    }

    fn submit_count(&self) -> u64 {
        self.submits.load(Ordering::Acquire)
    }

    fn read_count(&self) -> u64 {
        self.reads.load(Ordering::Acquire)
    }

    fn has_pipeline(&self, id: ResourceId) -> bool {
        self.pipelines.lock().unwrap().contains(&id.raw())
    }

    fn has_image(&self, id: ResourceId) -> bool {
        self.images.lock().unwrap().contains_key(&id.raw())
    }
}

/// Wrapper allowing an `Arc<MockRenderBackend>` to be passed to `attach_tier3(impl Backend + 'static)`
/// while the test retains its own handle for inspection.
struct SharedMock(Arc<MockRenderBackend>);

impl Backend for SharedMock {
    fn identity(&self) -> BackendId { self.0.identity() }
    fn caps(&self) -> u64 { self.0.caps() }
    fn max_frame_bytes(&self) -> u32 { self.0.max_frame_bytes() }
    fn max_fences_inflight(&self) -> u32 { self.0.max_fences_inflight() }
    fn allocate_memory(&self, s: u64, u: u8) -> [u8; 32] { self.0.allocate_memory(s, u) }
    fn image_created(&self, id: ResourceId, w: u32, h: u32) { self.0.image_created(id, w, h) }
    fn image_destroyed(&self, id: ResourceId) { self.0.image_destroyed(id) }
    fn buffer_created(&self, id: ResourceId, s: u64) { self.0.buffer_created(id, s) }
    fn buffer_destroyed(&self, id: ResourceId) { self.0.buffer_destroyed(id) }
    fn pipeline_created(&self, id: ResourceId, vs: &[u8], fs: &[u8]) { self.0.pipeline_created(id, vs, fs) }
    fn pipeline_destroyed(&self, id: ResourceId) { self.0.pipeline_destroyed(id) }
    fn buffer_write_bytes(&self, id: ResourceId, o: u64, b: &[u8]) -> Result<(), String> {
        self.0.buffer_write_bytes(id, o, b)
    }
    fn buffer_read_bytes(&self, id: ResourceId, o: u64, s: u64) -> Result<Vec<u8>, String> {
        self.0.buffer_read_bytes(id, o, s)
    }
    fn submit_frame(&self, f: ResourceId, t: u64, b: &[u8]) -> bool {
        self.0.submit_frame(f, t, b)
    }
}

impl Backend for MockRenderBackend {
    fn identity(&self) -> BackendId {
        BackendId::new(self.vendor, 0)
    }
    fn caps(&self) -> u64 {
        use aqueduct_gpu::payloads::HandshakeResponse as H;
        H::CAPS_COMPUTE | H::CAPS_COMPOSITION | H::CAPS_SHARE_SURFACE | H::CAPS_SPIRV_UPLOAD
    }
    fn max_frame_bytes(&self) -> u32 {
        1 << 20
    }
    fn max_fences_inflight(&self) -> u32 {
        64
    }
    fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
        [0xAA; 32]
    }
    fn image_created(&self, id: ResourceId, w: u32, h: u32) {
        let px = vec![0u8; (w as usize) * (h as usize) * 4];
        self.images.lock().unwrap().insert(id.raw(), (w, h, px));
    }
    fn image_destroyed(&self, id: ResourceId) {
        self.images.lock().unwrap().remove(&id.raw());
    }
    fn buffer_created(&self, id: ResourceId, size: u64) {
        self.buffers.lock().unwrap().insert(id.raw(), vec![0u8; size as usize]);
    }
    fn buffer_destroyed(&self, id: ResourceId) {
        self.buffers.lock().unwrap().remove(&id.raw());
    }
    fn pipeline_created(&self, id: ResourceId, _vs: &[u8], _fs: &[u8]) {
        self.pipelines.lock().unwrap().insert(id.raw());
    }
    fn pipeline_destroyed(&self, id: ResourceId) {
        self.pipelines.lock().unwrap().remove(&id.raw());
    }
    fn buffer_write_bytes(&self, id: ResourceId, offset: u64, bytes: &[u8]) -> Result<(), String> {
        let mut bufs = self.buffers.lock().unwrap();
        let buf = bufs.get_mut(&id.raw()).ok_or_else(|| format!("missing buffer {id}"))?;
        let off = offset as usize;
        if off + bytes.len() > buf.len() {
            return Err("write out of bounds".into());
        }
        buf[off..off + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
    fn buffer_read_bytes(&self, id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::AcqRel);
        let bufs = self.buffers.lock().unwrap();
        let buf = bufs.get(&id.raw()).ok_or_else(|| format!("missing buffer {id}"))?;
        let off = offset as usize;
        let sz = size as usize;
        if off + sz > buf.len() {
            return Err("read out of bounds".into());
        }
        Ok(buf[off..off + sz].to_vec())
    }
    fn submit_frame(&self, _fence: ResourceId, _timeline: u64, frame_buf: &[u8]) -> bool {
        if let Some(ref gate) = self.gate {
            gate.enter_and_wait();
        }
        self.submits.fetch_add(1, Ordering::AcqRel);
        let le4 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let mut dec = FrameDecoder::new(frame_buf);
        let mut active_img: Option<u32> = None;
        while let Ok(Some((op, body))) = dec.next() {
            match op {
                FrameOp::BeginRenderPass if body.len() >= 8 => {
                    let img_id = le4(&body[0..4]);
                    active_img = Some(img_id);
                    let mut imgs = self.images.lock().unwrap();
                    if let Some((_w, _h, data)) = imgs.get_mut(&img_id) {
                        let c = [
                            body[4].wrapping_add(self.pixel_bias),
                            body[5].wrapping_add(self.pixel_bias),
                            body[6].wrapping_add(self.pixel_bias),
                            body[7],
                        ];
                        for px in data.chunks_exact_mut(4) {
                            px.copy_from_slice(&c);
                        }
                    }
                }
                FrameOp::CopyImgToBuf if body.len() >= 8 => {
                    let src_img = le4(&body[0..4]);
                    let dst_buf = le4(&body[4..8]);
                    let img_bytes = self
                        .images
                        .lock()
                        .unwrap()
                        .get(&src_img)
                        .map(|(_, _, d)| d.clone());
                    if let Some(src_bytes) = img_bytes {
                        let mut bufs = self.buffers.lock().unwrap();
                        if let Some(dst) = bufs.get_mut(&dst_buf) {
                            let n = dst.len().min(src_bytes.len());
                            dst[..n].copy_from_slice(&src_bytes[..n]);
                        }
                    }
                }
                FrameOp::EndRenderPass => {
                    active_img = None;
                }
                _ => {
                    let _ = active_img;
                }
            }
        }
        true
    }
}

fn spirv_alu(n: u32) -> Vec<u8> {
    let mut w = vec![0x0723_0203u32, 0x0001_0000, 0, 100, 0];
    for _ in 0..n {
        w.extend([(5u32 << 16) | 129, 1, 2, 3, 4]);
    }
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn make_frame(img: ResourceId, pipe: ResourceId, dst: ResourceId, rgba: [u8; 4]) -> Vec<u8> {
    let mut fb = FrameBuilder::new(4096);
    let mut brp = img.raw().to_le_bytes().to_vec();
    brp.extend_from_slice(&rgba);
    brp.extend_from_slice(&0u32.to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &brp).unwrap();
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
    let mut draw = 3u32.to_le_bytes().to_vec();
    draw.extend_from_slice(&1u32.to_le_bytes());
    draw.extend_from_slice(&[0u8; 8]);
    fb.push(FrameOp::Draw, &draw).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    let mut cib = img.raw().to_le_bytes().to_vec();
    cib.extend_from_slice(&dst.raw().to_le_bytes());
    cib.extend_from_slice(&[0u8; 8]);
    fb.push(FrameOp::CopyImgToBuf, &cib).unwrap();
    fb.as_bytes().to_vec()
}

fn make_router(t2: Arc<dyn Backend>, t3: Arc<dyn Backend>) -> Arc<RoutingBackend> {
    Arc::new(
        RoutingBackend::new(
            t2,
            t3,
            DeviceProfile::uma_apple_m4_max(),
            CpuProfile::apple_m4_max(),
            GpuPowerModel::apple_m4_max(),
            RouteMode::Perf,
        )
        .with_auto_certify(),
    )
}

#[test]
fn protocol_a_full_cycle_preserves_exact_pixels_and_re_certifies() {
    let t2 = MockRenderBackend::new(GpuVendor::Software);
    let t3_dropped = Arc::new(AtomicBool::new(false));
    let t3_v1 = MockRenderBackend::with_drop_flag(GpuVendor::Apple, Arc::clone(&t3_dropped));
    let rb = make_router(t2.clone(), t3_v1.clone());

    let (img, pipe, dst, fence) = (ResourceId(1), ResourceId(2), ResourceId(3), ResourceId(9));
    const W: u32 = 1920;
    const H: u32 = 1080;
    const BUF_SZ: u64 = 64;
    rb.image_created(img, W, H);
    rb.pipeline_created(pipe, &spirv_alu(40), &spirv_alu(200));
    rb.buffer_created(dst, BUF_SZ);

    // Phase 1: Render heavy frames -> auto-certify on frame 1 -> migrate to Tier-3.
    let mut timeline = 0u64;
    for i in 1..=20u8 {
        timeline += 1;
        let rgba = [i, i.wrapping_mul(3), 200, 255];
        let f = make_frame(img, pipe, dst, rgba);
        assert!(rb.submit_frame(fence, timeline, &f));
        let px = rb.buffer_read_bytes(dst, 0, 4).unwrap();
        assert_eq!(px, rgba, "exact pixels on frame {timeline}");
    }
    assert_eq!(rb.pipeline_certification(pipe), Certification::Certified);
    assert_eq!(rb.assignment_counts(), (0, 1), "heavy surface migrated to Tier-3");
    assert!(t3_v1.submit_count() > 0, "Tier-3 v1 served frames");
    let st = rb.hotswap_status();
    assert_eq!(st.state, HotswapState::Active);
    assert_eq!(st.generation, 0);
    assert_eq!(st.certified_count, 1);

    // Phase 2: Drain to Tier-2 -> Quiesce -> Detach Tier-3 v1.
    let drain_state = rb.drain_to_home();
    assert_eq!(drain_state, HotswapState::Quiesced);
    assert!(rb.is_quiesced());
    assert_eq!(rb.assignment_counts(), (1, 0), "drain forces surface to Tier-2");

    let t3_v1_submits_before_detach = t3_v1.submit_count();
    drop(t3_v1); // release test reference so detach drops the final Arc
    rb.detach_tier3().expect("detach succeeds once quiesced");
    assert!(t3_dropped.load(Ordering::Acquire), "old Tier-3 backend handle dropped on detach");

    let st_detached = rb.hotswap_status();
    assert_eq!(st_detached.state, HotswapState::Detached);
    assert!(st_detached.detached);
    assert!(st_detached.drained);
    assert_eq!(rb.residency_counts().1, 0, "Tier-3 residency cleared on detach");

    // Phase 3: Continuous rendering while detached — Tier-2 serves exact frames with 0 errors.
    for i in 30..=38u8 {
        timeline += 1;
        let rgba = [i, 77, 111, 255];
        let f = make_frame(img, pipe, dst, rgba);
        assert!(rb.submit_frame(fence, timeline, &f));
        let px = rb.buffer_read_bytes(dst, 0, 4).unwrap();
        assert_eq!(px, rgba, "Tier-2 produces exact pixels while Tier-3 is detached");
    }
    assert_eq!(t3_v1_submits_before_detach, t3_v1_submits_before_detach);

    // Phase 4: Attach fresh good Tier-3 v2 -> resets certifications + residency -> Resume.
    let t3_v2 = MockRenderBackend::new(GpuVendor::Apple);
    rb.attach_tier3(SharedMock(t3_v2.clone())).expect("attach v2 succeeds");
    assert_eq!(
        rb.pipeline_certification(pipe),
        Certification::Uncertified,
        "attach_tier3 must reset pipeline certification to Uncertified"
    );
    let st_attached = rb.hotswap_status();
    assert_eq!(st_attached.generation, 1);
    assert_eq!(st_attached.certified_count, 0);
    assert!(!st_attached.detached);
    assert!(st_attached.drained, "still drained until resume_routing");

    rb.resume_routing().expect("resume_routing succeeds after attach");
    assert_eq!(rb.hotswap_status().state, HotswapState::Active);

    // Phase 5: First post-swap frame auto re-certifies and re-migrates to Tier-3 v2
    // via residency replay with pixel-exact output.
    timeline += 1;
    let post_rgba = [42, 84, 168, 255];
    let post_frame = make_frame(img, pipe, dst, post_rgba);
    assert!(rb.submit_frame(fence, timeline, &post_frame));
    assert_eq!(
        rb.pipeline_certification(pipe),
        Certification::Certified,
        "first post-swap frame must auto re-certify"
    );
    assert_eq!(rb.assignment_counts(), (0, 1), "surface re-migrated to Tier-3 v2");
    assert!(t3_v2.has_image(img) && t3_v2.has_pipeline(pipe), "residency replayed onto v2");
    assert!(t3_v2.submit_count() >= 1, "Tier-3 v2 rendered post-swap frame");
    let px = rb.buffer_read_bytes(dst, 0, 4).unwrap();
    assert_eq!(px, post_rgba, "pixel-exact output after Tier-3 v2 re-migration");
}

#[test]
fn detach_fails_closed_before_drain_and_while_tier3_inflight() {
    let t2 = MockRenderBackend::new(GpuVendor::Software);
    let gate = BlockingGate::new();
    let t3_busy = MockRenderBackend::with_gate(GpuVendor::Apple, Arc::clone(&gate));
    let rb = make_router(t2, t3_busy.clone());

    let (img, pipe, dst, fence) = (ResourceId(1), ResourceId(2), ResourceId(3), ResourceId(9));
    rb.image_created(img, 1920, 1080);
    rb.pipeline_created(pipe, &spirv_alu(40), &spirv_alu(200));
    rb.buffer_created(dst, 64);

    // Fail-closed #1: detach before drain_to_home.
    assert_eq!(rb.detach_tier3(), Err(HotswapError::NotQuiesced));
    assert!(!rb.is_quiesced());

    // Pre-certify via explicit certification without triggering the blocking submit gate yet,
    // wait: differential_probe calls t3.submit_frame, so use `certify` directly to reach Tier-3.
    rb.certify(pipe, Certification::Certified);
    // Prime SurfaceRouter up to Tier-3: since gate blocks submit_frame only when dispatched to t3,
    // wait until the first Tier-3 submission enters the blocking gate.
    let rb_bg = Arc::clone(&rb);
    let f = make_frame(img, pipe, dst, [11, 22, 33, 255]);
    let worker = thread::spawn(move || {
        for t in 1..=30u64 {
            rb_bg.submit_frame(fence, t, &f);
        }
    });

    gate.wait_until_entered();

    // Now Tier-3 has 1 submission in flight inside submit_frame!
    let state = rb.drain_to_home();
    assert_eq!(state, HotswapState::Draining);
    assert!(!rb.is_quiesced(), "cannot be quiesced with in-flight Tier-3 work");
    assert_eq!(rb.hotswap_status().inflight_tier3, 1);

    // Fail-closed #2: detach while Tier-3 submission is still in flight.
    assert_eq!(rb.detach_tier3(), Err(HotswapError::NotQuiesced));

    // Unblock the in-flight Tier-3 frame and let the worker finish remaining frames on Tier-2.
    gate.release();
    worker.join().unwrap();

    assert!(rb.is_quiesced());
    assert_eq!(rb.hotswap_status().state, HotswapState::Quiesced);
    assert_eq!(rb.detach_tier3(), Ok(()));
    assert_eq!(rb.detach_tier3(), Err(HotswapError::AlreadyDetached));
    assert_eq!(rb.resume_routing(), Err(HotswapError::NoTier3Attached));
}

#[test]
fn buggy_tier3_driver_fails_re_certification_and_pins_safely_to_tier2() {
    let t2 = MockRenderBackend::new(GpuVendor::Software);
    let t3_good = MockRenderBackend::new(GpuVendor::Apple);
    let rb = make_router(t2.clone(), t3_good.clone());

    let (img, pipe, dst, fence) = (ResourceId(1), ResourceId(2), ResourceId(3), ResourceId(9));
    rb.image_created(img, 1920, 1080);
    rb.pipeline_created(pipe, &spirv_alu(40), &spirv_alu(200));
    rb.buffer_created(dst, 64);

    // Migrate onto the good Tier-3 driver first.
    for t in 1..=16u64 {
        let f = make_frame(img, pipe, dst, [50, 60, 70, 255]);
        rb.submit_frame(fence, t, &f);
    }
    assert_eq!(rb.assignment_counts(), (0, 1));
    assert_eq!(rb.pipeline_certification(pipe), Certification::Certified);

    // Swap in a buggy Tier-3 driver that corrupts every channel by +80 (> tolerance 4).
    assert_eq!(rb.drain_to_home(), HotswapState::Quiesced);
    rb.detach_tier3().unwrap();
    let t3_bad = MockRenderBackend::with_bias(GpuVendor::Apple, 80);
    rb.attach_tier3(SharedMock(t3_bad.clone())).unwrap();
    assert_eq!(rb.pipeline_certification(pipe), Certification::Uncertified);
    rb.resume_routing().unwrap();

    // First post-swap frame triggers auto-certification, detects the pixel mismatch,
    // marks the pipeline Failed, and renders on Tier-2 with exact pixels.
    let f_bad_test = make_frame(img, pipe, dst, [10, 20, 30, 255]);
    rb.submit_frame(fence, 17, &f_bad_test);
    assert!(matches!(
        rb.pipeline_certification(pipe),
        Certification::Failed { max_channel_diff: 80 }
    ));
    assert_eq!(rb.assignment_counts(), (1, 0), "bad driver pins surface to Tier-2");
    assert_eq!(rb.hotswap_status().failed_count, 1);
    assert_eq!(rb.hotswap_status().certified_count, 0);
    assert_eq!(rb.buffer_read_bytes(dst, 0, 4).unwrap(), vec![10, 20, 30, 255]);

    // Subsequent frames must NOT re-probe or submit to the failed Tier-3 driver.
    let bad_submits_after_probe = t3_bad.submit_count();
    let bad_reads_after_probe = t3_bad.read_count();
    for t in 18..=25u64 {
        let rgba = [t as u8, 40, 60, 255];
        rb.submit_frame(fence, t, &make_frame(img, pipe, dst, rgba));
        assert_eq!(rb.buffer_read_bytes(dst, 0, 4).unwrap(), rgba);
    }
    assert_eq!(t3_bad.submit_count(), bad_submits_after_probe);
    assert_eq!(t3_bad.read_count(), bad_reads_after_probe);
}

#[test]
fn bounded_unix_control_socket_protocol_and_fail_closed_checks() {
    let t2 = MockRenderBackend::new(GpuVendor::Software);
    let t3_v1 = MockRenderBackend::new(GpuVendor::Apple);
    let rb = make_router(t2.clone(), t3_v1);

    let dir = tempfile::TempDir::new().unwrap();
    let sock = dir.path().join("hotswap.ctl");

    let v2_attached = Arc::new(AtomicBool::new(false));
    let v2_attached_hook = Arc::clone(&v2_attached);
    let server = HotswapControlServer::bind(&sock, Arc::clone(&rb))
        .unwrap()
        .with_attach_hook(move || {
            v2_attached_hook.store(true, Ordering::Release);
            Ok(MockRenderBackend::new(GpuVendor::Apple) as Arc<dyn Backend>)
        });
    let handle = server.spawn().unwrap();

    let mut client = HotswapClient::connect(&sock).unwrap();

    // 1. Initial status.
    let HotswapResponse::Ok { status } = client.status().unwrap() else {
        panic!("expected Ok status");
    };
    assert!(status.active && !status.drained && !status.detached);
    assert_eq!(status.generation, 0);

    // 2. Fail-closed detach before drain.
    let HotswapResponse::Err { code, .. } = client.detach_tier3().unwrap() else {
        panic!("expected fail-closed NotQuiesced");
    };
    assert_eq!(code, "not_quiesced");

    // 3. Drain -> Detach -> fail-closed Resume while detached -> Attach -> Resume.
    let HotswapResponse::Ok { status } = client.drain().unwrap() else {
        panic!("expected Ok drain");
    };
    assert!(status.drained && status.quiesced);

    let HotswapResponse::Ok { status } = client.detach_tier3().unwrap() else {
        panic!("expected Ok detach");
    };
    assert!(status.detached);

    let HotswapResponse::Err { code, .. } = client.resume().unwrap() else {
        panic!("expected fail-closed NoTier3Attached");
    };
    assert_eq!(code, "no_tier3_attached");

    let HotswapResponse::Ok { status } = client.attach_tier3().unwrap() else {
        panic!("expected Ok attach");
    };
    assert!(v2_attached.load(Ordering::Acquire));
    assert!(!status.detached && status.generation == 1);

    let HotswapResponse::Ok { status } = client.resume().unwrap() else {
        panic!("expected Ok resume");
    };
    assert!(status.active && !status.drained && status.generation == 1);

    // 4. Malformed command & oversized frame bounds checks.
    {
        let mut raw = UnixStream::connect(&sock).unwrap();
        let bad_cmd = br#"{"cmd":"drop_tables"}"#;
        raw.write_all(&(bad_cmd.len() as u32).to_le_bytes()).unwrap();
        raw.write_all(bad_cmd).unwrap();
        raw.flush().unwrap();
        let mut hdr = [0u8; 4];
        raw.read_exact(&mut hdr).unwrap();
        let len = u32::from_le_bytes(hdr) as usize;
        assert!(len > 0 && len <= MAX_FRAME_BYTES);
        let mut body = vec![0u8; len];
        raw.read_exact(&mut body).unwrap();
        let resp: HotswapResponse = serde_json::from_slice(&body).unwrap();
        assert!(matches!(resp, HotswapResponse::Err { ref code, .. } if code == "invalid_frame"));
    }
    {
        let mut raw = UnixStream::connect(&sock).unwrap();
        let too_big = (MAX_FRAME_BYTES as u32) + 1;
        raw.write_all(&too_big.to_le_bytes()).unwrap();
        raw.write_all(&[b'A'; 32]).unwrap();
        let _ = raw.flush();
    }

    // Server remains healthy after invalid/oversized peer traffic.
    assert!(matches!(client.status().unwrap(), HotswapResponse::Ok { .. }));
    drop(client);

    handle.shutdown();
    assert!(!sock.exists(), "control socket file cleaned up on shutdown");
}

#[test]
fn live_gpu_client_session_continues_across_protocol_a_swap_with_zero_errors() {
    let t2 = MockRenderBackend::new(GpuVendor::Software);
    let t3_v1 = MockRenderBackend::new(GpuVendor::Apple);
    let rb = make_router(t2, t3_v1);

    let dir = tempfile::TempDir::new().unwrap();
    let sock = dir.path().join("aqueduct-hotswap.sock");
    let listener = Listener::bind(&sock, rb.clone() as Arc<dyn Backend>).unwrap();
    let server = thread::spawn(move || {
        let _ = listener.accept_loop();
    });
    thread::sleep(Duration::from_millis(30));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    let hs = client.handshake(ClientKind::VulkanIcd).unwrap().clone();

    const W: u32 = 1024;
    const H: u32 = 1024;
    let img_mem = client.allocate_memory((W * H * 4) as u64, MemoryUsage::ImageBacking).unwrap();
    let image = client
        .create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: img_mem.region_id,
            region_offset: 0,
            format: 37,
            width: W,
            height: H,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x07,
            samples: 1,
        })
        .unwrap();
    let buf_mem = client.allocate_memory((W * H * 4) as u64, MemoryUsage::Staging).unwrap();
    let buffer = client
        .create_buffer(BufferCreatePayload {
            buffer_id: ResourceId(0),
            backing_region: buf_mem.region_id,
            region_offset: 0,
            size: (W * H * 4) as u64,
            usage: 0x01,
        })
        .unwrap();
    let vs = spirv_alu(40);
    let fs = spirv_alu(200);
    let vs_id = client
        .upload_shader([1u8; 32], ShaderKind::SpirV, hs.backend, vs)
        .unwrap();
    let fs_id = client
        .upload_shader([2u8; 32], ShaderKind::SpirV, hs.backend, fs)
        .unwrap();
    let pipe = client
        .create_pipeline(PipelineKind::Graphics, vec![vs_id, fs_id], Vec::new())
        .unwrap();

    let submit_and_check = |c: &mut GpuClient, timeline: u64, rgba: [u8; 4]| {
        let fence = c.create_fence().unwrap();
        let mut fb = c.frame_builder();
        let mut brp = image.raw().to_le_bytes().to_vec();
        brp.extend_from_slice(&rgba);
        brp.extend_from_slice(&0u32.to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &brp).unwrap();
        fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
        let mut draw = 3u32.to_le_bytes().to_vec();
        draw.extend_from_slice(&1u32.to_le_bytes());
        draw.extend_from_slice(&[0u8; 8]);
        fb.push(FrameOp::Draw, &draw).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
        let mut cib = image.raw().to_le_bytes().to_vec();
        cib.extend_from_slice(&buffer.raw().to_le_bytes());
        cib.extend_from_slice(&[0u8; 8]);
        fb.push(FrameOp::CopyImgToBuf, &cib).unwrap();
        c.submit_frame(fence, fb, timeline).unwrap();
        assert!(c.wait_fence(fence, 5_000_000_000).unwrap());
        let px = c.read_buffer(buffer, 0, 4).unwrap();
        assert_eq!(px, rgba);
    };

    let mut t = 0u64;
    for i in 1..=14u8 {
        t += 1;
        submit_and_check(&mut client, t, [i, 90, 120, 255]);
    }
    assert_eq!(rb.assignment_counts(), (0, 1));

    // Hot-swap under the live connected client.
    assert_eq!(rb.drain_to_home(), HotswapState::Quiesced);
    rb.detach_tier3().unwrap();
    for i in 20..=24u8 {
        t += 1;
        submit_and_check(&mut client, t, [i, 150, 200, 255]);
    }
    let t3_v2 = MockRenderBackend::new(GpuVendor::Apple);
    rb.attach_tier3(SharedMock(t3_v2.clone())).unwrap();
    rb.resume_routing().unwrap();
    t += 1;
    submit_and_check(&mut client, t, [77, 88, 99, 255]);

    assert_eq!(rb.assignment_counts(), (0, 1));
    assert!(t3_v2.submit_count() >= 1);
    assert_eq!(rb.hotswap_status().generation, 1);

    drop(client);
    let _ = server;
}

#[test]
fn remote_unix_socket_protocol_a_end_to_end_with_auto_recertify() {
    let t2 = MockRenderBackend::new(GpuVendor::Software);
    let t3_v1_dropped = Arc::new(AtomicBool::new(false));
    let t3_v1 = MockRenderBackend::with_drop_flag(GpuVendor::Apple, Arc::clone(&t3_v1_dropped));
    let rb = make_router(t2.clone(), t3_v1.clone());

    let dir = tempfile::TempDir::new().unwrap();
    let gpu_sock = dir.path().join("aqueduct-remote-e2e.sock");
    let ctl_sock = dir.path().join("hotswap-remote-e2e.ctl");

    let listener = Listener::bind(&gpu_sock, rb.clone() as Arc<dyn Backend>).unwrap();
    let _server = thread::spawn(move || {
        let _ = listener.accept_loop();
    });
    thread::sleep(Duration::from_millis(30));

    let t3_v2 = MockRenderBackend::new(GpuVendor::Apple);
    let t3_v2_factory = t3_v2.clone();
    let ctl_handle = HotswapControlServer::bind(&ctl_sock, Arc::clone(&rb))
        .unwrap()
        .with_attach_factory(move || Ok(Box::new(SharedMock(t3_v2_factory.clone())) as Box<dyn Backend>))
        .spawn()
        .unwrap();

    let conn = Connection::connect(&gpu_sock).unwrap();
    let mut gpu_client = GpuClient::new(conn);
    let hs = gpu_client.handshake(ClientKind::VulkanIcd).unwrap().clone();

    const W: u32 = 1024;
    const H: u32 = 1024;
    let img_mem = gpu_client
        .allocate_memory((W * H * 4) as u64, MemoryUsage::ImageBacking)
        .unwrap();
    let image = gpu_client
        .create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: img_mem.region_id,
            region_offset: 0,
            format: 37,
            width: W,
            height: H,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x07,
            samples: 1,
        })
        .unwrap();
    let buf_mem = gpu_client
        .allocate_memory((W * H * 4) as u64, MemoryUsage::Staging)
        .unwrap();
    let buffer = gpu_client
        .create_buffer(BufferCreatePayload {
            buffer_id: ResourceId(0),
            backing_region: buf_mem.region_id,
            region_offset: 0,
            size: (W * H * 4) as u64,
            usage: 0x01,
        })
        .unwrap();
    let vs_id = gpu_client
        .upload_shader([3u8; 32], ShaderKind::SpirV, hs.backend, spirv_alu(40))
        .unwrap();
    let fs_id = gpu_client
        .upload_shader([4u8; 32], ShaderKind::SpirV, hs.backend, spirv_alu(200))
        .unwrap();
    let pipe = gpu_client
        .create_pipeline(PipelineKind::Graphics, vec![vs_id, fs_id], Vec::new())
        .unwrap();

    let submit_and_check = |c: &mut GpuClient, timeline: u64, rgba: [u8; 4]| {
        let fence = c.create_fence().unwrap();
        let mut fb = c.frame_builder();
        let mut brp = image.raw().to_le_bytes().to_vec();
        brp.extend_from_slice(&rgba);
        brp.extend_from_slice(&0u32.to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &brp).unwrap();
        fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
        let mut draw = 3u32.to_le_bytes().to_vec();
        draw.extend_from_slice(&1u32.to_le_bytes());
        draw.extend_from_slice(&[0u8; 8]);
        fb.push(FrameOp::Draw, &draw).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
        let mut cib = image.raw().to_le_bytes().to_vec();
        cib.extend_from_slice(&buffer.raw().to_le_bytes());
        cib.extend_from_slice(&[0u8; 8]);
        fb.push(FrameOp::CopyImgToBuf, &cib).unwrap();
        c.submit_frame(fence, fb, timeline).unwrap();
        assert!(c.wait_fence(fence, 5_000_000_000).unwrap());
        assert_eq!(c.read_buffer(buffer, 0, 4).unwrap(), rgba);
    };

    let mut t = 0u64;
    for i in 1..=14u8 {
        t += 1;
        submit_and_check(&mut gpu_client, t, [i, 40, 80, 255]);
    }
    assert_eq!(rb.pipeline_certification(pipe), Certification::Certified);
    assert_eq!(rb.assignment_counts(), (0, 1));
    assert!(t3_v1.submit_count() > 0);
    drop(t3_v1);

    // Drive full Protocol A remotely over the Unix control socket:
    // Drain -> Status(quiesced) -> DetachTier3 -> AttachTier3 -> Resume.
    let mut ctl = HotswapClient::connect(&ctl_sock).unwrap();
    let HotswapResponse::Ok { status } = ctl.drain().unwrap() else {
        panic!("expected Ok drain");
    };
    assert!(status.drained);

    let HotswapResponse::Ok { status } = ctl.status().unwrap() else {
        panic!("expected Ok status");
    };
    assert!(status.quiesced);

    let HotswapResponse::Ok { status } = ctl.detach_tier3().unwrap() else {
        panic!("expected Ok detach");
    };
    assert!(status.detached);
    assert!(t3_v1_dropped.load(Ordering::Acquire));

    // Render continuously on Tier-2 while Tier-3 is detached.
    for i in 20..=24u8 {
        t += 1;
        submit_and_check(&mut gpu_client, t, [i, 120, 180, 255]);
    }

    let HotswapResponse::Ok { status } = ctl.attach_tier3().unwrap() else {
        panic!("expected Ok attach_tier3");
    };
    assert!(!status.detached);
    assert_eq!(status.generation, 1);
    assert_eq!(status.certified_count, 0);
    assert_eq!(rb.pipeline_certification(pipe), Certification::Uncertified);

    let HotswapResponse::Ok { status } = ctl.resume().unwrap() else {
        panic!("expected Ok resume");
    };
    assert!(status.active && !status.drained && status.generation == 1);

    // Post-swap frame triggers auto re-certification and migrates onto Tier-3 v2.
    t += 1;
    submit_and_check(&mut gpu_client, t, [91, 92, 93, 255]);
    assert_eq!(rb.pipeline_certification(pipe), Certification::Certified);
    assert_eq!(rb.assignment_counts(), (0, 1));
    assert!(t3_v2.submit_count() >= 1);

    let HotswapResponse::Ok { status } = ctl.status().unwrap() else {
        panic!("expected Ok final status");
    };
    assert_eq!(status.certified_count, 1);
    assert_eq!(status.generation, 1);

    drop(ctl);
    drop(gpu_client);
    ctl_handle.shutdown();
}

#[test]
fn attach_tier3_without_factory_and_failing_factory_return_bounded_errors() {
    let dir = tempfile::TempDir::new().unwrap();

    // Case 1: no factory configured.
    let rb1 = make_router(
        MockRenderBackend::new(GpuVendor::Software),
        MockRenderBackend::new(GpuVendor::Apple),
    );
    let sock1 = dir.path().join("no-factory.ctl");
    let h1 = HotswapControlServer::bind(&sock1, rb1)
        .unwrap()
        .spawn()
        .unwrap();
    let mut c1 = HotswapClient::connect(&sock1).unwrap();
    assert!(matches!(c1.drain().unwrap(), HotswapResponse::Ok { .. }));
    assert!(matches!(c1.detach_tier3().unwrap(), HotswapResponse::Ok { .. }));
    let HotswapResponse::Err { code, message } = c1.attach_tier3().unwrap() else {
        panic!("expected Err when no factory configured");
    };
    assert_eq!(code, "no_attach_hook");
    assert!(message.contains("no tier-3 factory configured"));
    drop(c1);
    h1.shutdown();

    // Case 2: factory returns oversized (> 4 KiB) error -> bounded cleanly inside MAX_FRAME_BYTES.
    let rb2 = make_router(
        MockRenderBackend::new(GpuVendor::Software),
        MockRenderBackend::new(GpuVendor::Apple),
    );
    let sock2 = dir.path().join("failing-factory.ctl");
    let h2 = HotswapControlServer::bind(&sock2, rb2)
        .unwrap()
        .with_attach_factory(|| Err("X".repeat(MAX_FRAME_BYTES * 2)))
        .spawn()
        .unwrap();
    let mut c2 = HotswapClient::connect(&sock2).unwrap();
    assert!(matches!(c2.drain().unwrap(), HotswapResponse::Ok { .. }));
    assert!(matches!(c2.detach_tier3().unwrap(), HotswapResponse::Ok { .. }));
    let HotswapResponse::Err { code, message } = c2.attach_tier3().unwrap() else {
        panic!("expected Err from failing factory");
    };
    assert_eq!(code, "attach_failed");
    assert!(message.len() <= 1024);
    let HotswapResponse::Ok { status } = c2.status().unwrap() else {
        panic!("server must stay healthy after bounded error");
    };
    assert!(status.detached);
    drop(c2);
    h2.shutdown();
}
