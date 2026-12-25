//! Two clients of one host each number their resource ids from 1. These
//! tests check that one session can't reach another's objects: not by a
//! direct op, not by an id inside a frame, and not by ending.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct::Connection;
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::payloads::{BufferCreatePayload, ClientKind, MemoryUsage};
use aqueduct_gpu::FrameBuilder;
use aqueduct_gpu_client::GpuClient;
use aqueduct_gpu_host::{Backend, BackendFactory, Listener, Tier2Backend, Tier2Registry};
use atrium_spv_loader::LoaderConfig;
use tempfile::TempDir;

fn tmp_socket(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("aqueduct-gpu-iso-{}-{name}.sock", std::process::id()))
}

fn registry(dir: &TempDir) -> Arc<Tier2Registry> {
    Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        // No shader is compiled here.
        compile_binary: "/nonexistent/atrium-spv-compile".into(),
    }))
}

fn serve(listener: Listener) {
    thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));
}

fn client(sock: &std::path::Path) -> GpuClient {
    let mut c = GpuClient::new(Connection::connect(sock).unwrap());
    c.handshake(ClientKind::FrescodRenderer).unwrap();
    c
}

fn buffer(c: &mut GpuClient, mem: ResourceId, fill: u8) -> ResourceId {
    let id = c.create_buffer(BufferCreatePayload {
        buffer_id: ResourceId(0), backing_region: mem, region_offset: 0, size: 16, usage: 0,
    }).unwrap();
    c.write_buffer(id, 0, vec![fill; 16]).unwrap();
    id
}

/// `FillBuffer` of the whole of `id` with `word`, then wait for it.
fn fill_in_frame(c: &mut GpuClient, id: ResourceId, word: u32) {
    let mut body = Vec::new();
    body.extend_from_slice(&id.raw().to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&u64::MAX.to_le_bytes());
    body.extend_from_slice(&word.to_le_bytes());
    let mut frame = FrameBuilder::new(1 << 20);
    frame.push(FrameOp::FillBuffer, &body).unwrap();
    let fence = c.create_fence().unwrap();
    c.submit_frame(fence, frame, 1).unwrap();
    let _ = c.wait_fence(fence, 2_000_000_000);
}

/// Waits until the host has ended the session behind `c`.
fn hang_up(c: GpuClient) {
    drop(c);
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn a_session_cannot_reach_another_sessions_objects() {
    let dir = TempDir::new().unwrap();
    let reg = registry(&dir);
    let sock = tmp_socket("per-session");
    let factory: BackendFactory = Arc::new(move || {
        Ok(Arc::new(Tier2Backend::new(Arc::clone(&reg))) as Arc<dyn Backend>)
    });
    serve(Listener::bind_per_session(&sock, factory).unwrap());

    let mut a = client(&sock);
    let a_mem = a.allocate_memory(4096, MemoryUsage::BufferBacking).unwrap().region_id;
    let a_first = buffer(&mut a, a_mem, 7);
    let a_second = buffer(&mut a, a_mem, 7);

    // B makes the same ids as A in the same order, so its one buffer is
    // numbered like A's first; A's second is an id B never made.
    let mut b = client(&sock);
    let b_mem = b.allocate_memory(4096, MemoryUsage::BufferBacking).unwrap().region_id;
    assert_eq!(b_mem, a_mem, "the test needs both clients to number alike");
    let b_only = buffer(&mut b, b_mem, 9);
    assert_eq!(b_only, a_first);
    assert!(b.read_buffer(a_second, 0, 16).is_err(), "B read an id it never made");
    fill_in_frame(&mut b, a_second, 0xEEEE_EEEE);
    fill_in_frame(&mut b, b_only, 0x0909_0909);
    assert_eq!(b.read_buffer(b_only, 0, 16).unwrap(), vec![9; 16]);
    hang_up(b);

    assert_eq!(a.read_buffer(a_first, 0, 16).unwrap(), vec![7; 16],
        "B's write, frame or teardown reached A's buffer of the same id");
    assert_eq!(a.read_buffer(a_second, 0, 16).unwrap(), vec![7; 16],
        "B's frame reached a buffer only A made");
}

#[test]
fn a_shared_backend_serves_one_session_at_a_time() {
    let dir = TempDir::new().unwrap();
    let sock = tmp_socket("shared");
    let backend: Arc<dyn Backend> = Arc::new(Tier2Backend::new(registry(&dir)));
    serve(Listener::bind(&sock, backend).unwrap());

    let mut a = client(&sock);
    let a_mem = a.allocate_memory(4096, MemoryUsage::BufferBacking).unwrap().region_id;
    let a_buf = buffer(&mut a, a_mem, 7);

    // While A is connected, B is held and then refused: its handshake
    // gets no answer and the host closes it.
    let mut b = GpuClient::new(Connection::connect(&sock).unwrap());
    assert!(b.handshake(ClientKind::FrescodRenderer).is_err(), "B was served beside A");
    assert_eq!(a.read_buffer(a_buf, 0, 16).unwrap(), vec![7; 16]);

    // Once A has gone, the next client is served.
    hang_up(a);
    let mut c = client(&sock);
    let c_mem = c.allocate_memory(4096, MemoryUsage::BufferBacking).unwrap().region_id;
    let c_buf = buffer(&mut c, c_mem, 3);
    assert_eq!(c.read_buffer(c_buf, 0, 16).unwrap(), vec![3; 16]);
}

#[test]
fn a_listener_keeps_a_bounded_number_of_sessions_live() {
    use aqueduct_gpu_host::MAX_LIVE_SESSIONS;
    let dir = TempDir::new().unwrap();
    let reg = registry(&dir);
    let sock = tmp_socket("cap");
    let factory: BackendFactory = Arc::new(move || {
        Ok(Arc::new(Tier2Backend::new(Arc::clone(&reg))) as Arc<dyn Backend>)
    });
    serve(Listener::bind_per_session(&sock, factory).unwrap());

    let mut live: Vec<GpuClient> = (0..MAX_LIVE_SESSIONS).map(|_| client(&sock)).collect();
    let mut over = GpuClient::new(Connection::connect(&sock).unwrap());
    assert!(over.handshake(ClientKind::FrescodRenderer).is_err(),
        "a session past the limit was served");
    // One leaves; the next is served.
    hang_up(live.pop().unwrap());
    let mut next = client(&sock);
    let mem = next.allocate_memory(4096, MemoryUsage::BufferBacking).unwrap().region_id;
    let id = buffer(&mut next, mem, 5);
    assert_eq!(next.read_buffer(id, 0, 16).unwrap(), vec![5; 16]);
}
