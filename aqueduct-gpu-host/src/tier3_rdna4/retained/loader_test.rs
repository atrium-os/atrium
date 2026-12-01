//! Run retained workers through the Vulkan loader, Atrium ICD and checked
//! Aqueduct session. GIR interprets the stages named by the accepted F6 records.
use super::*;
use crate::tier3_rdna4::{shader, BACKEND_ID};
use crate::{Backend, Session};
use aqueduct_gpu::{backends::BackendId, payloads::HandshakeResponse as H, Tier2ComputeStateBlob};
use atrium_gpu_app::{
    session::{Arch, Placed, Rdna4},
    CodeHeader, OP_RECORD,
};
use atrium_rdna4_oracle::{Buffer, Case};
use std::{
    env, fs,
    os::unix::net::UnixListener,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct State {
    buffers: HashMap<ResourceId, Vec<u8>>,
    pipelines: HashMap<ResourceId, Pipeline>,
    programs: Vec<(CodeHeader, atrium_gir::Function, Vec<u8>)>,
    frames: usize,
}

struct Reference {
    state: Mutex<State>,
    jobs: PathBuf,
    preserve_channels: bool,
}

impl Backend for Reference {
    fn identity(&self) -> BackendId {
        BACKEND_ID
    }
    fn caps(&self) -> u64 {
        H::CAPS_COMPUTE | H::CAPS_SPIRV_UPLOAD | H::CAPS_CHECKED_COMPUTE
    }
    fn max_frame_bytes(&self) -> u32 {
        MAX_FRAME
    }
    fn max_fences_inflight(&self) -> u32 {
        1
    }
    fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
        [0; 32]
    }
    fn buffer_create_checked(&self, id: ResourceId, size: u64) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        if !s.buffers.is_empty() || size > 200000 {
            return Err("test fixture buffer limit".into());
        }
        s.buffers.insert(
            id,
            vec![0; usize::try_from(size).map_err(|_| "fixture buffer size")?],
        );
        Ok(())
    }
    fn buffer_write_bytes(&self, id: ResourceId, offset: u64, bytes: &[u8]) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        let start = usize::try_from(offset).map_err(|_| "fixture offset")?;
        s.buffers
            .get_mut(&id)
            .and_then(|b| b.get_mut(start..))
            .and_then(|b| b.get_mut(..bytes.len()))
            .ok_or("fixture write range")?
            .copy_from_slice(bytes);
        Ok(())
    }
    fn buffer_read_bytes(&self, id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
        let s = self.state.lock().unwrap();
        let start = usize::try_from(offset).map_err(|_| "fixture offset")?;
        let size = usize::try_from(size).map_err(|_| "fixture size")?;
        Ok(s.buffers
            .get(&id)
            .and_then(|b| b.get(start..))
            .and_then(|b| b.get(..size))
            .ok_or("fixture read range")?
            .to_vec())
    }
    fn register_compute_pipeline(
        &self,
        id: ResourceId,
        bytes: &[u8],
        state: &Tier2ComputeStateBlob,
    ) -> Result<(), String> {
        let kernel = shader::compile(bytes, state)?;
        let (header, machine) = CodeHeader::parse(&kernel.code).map_err(|e| format!("{e:?}"))?;
        let module = atrium_spv_frontend::translate(bytes).map_err(|e| format!("{e:?}"))?;
        let mut gir = atrium_gir::build::build(&module, 0).map_err(|e| format!("{e:?}"))?;
        atrium_gir::passes::optimize(&mut gir);
        let mut s = self.state.lock().unwrap();
        if s.programs.len() >= 3 {
            return Err("fixture pipeline quota".into());
        }
        let code = u32::try_from(s.programs.len()).map_err(|_| "fixture slot")?;
        s.pipelines.insert(
            id,
            Pipeline {
                code,
                access: kernel.access,
                num_workgroups: kernel.num_workgroups,
            },
        );
        s.programs.push((header, gir, machine.to_vec()));
        Ok(())
    }
    fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
        false
    }
    fn submit_frame_checked(&self, _: ResourceId, _: u64, cmd: &[u8]) -> Result<bool, String> {
        let mut s = self.state.lock().unwrap();
        let f = decode(cmd, &s.pipelines, |id| {
            s.buffers.get(&id).map(|b| Address {
                va: 0x10000000,
                size: b.len() as u32,
            })
        })?
        .ok_or("expected retained work")?;
        let w = f.window;
        let extent = w.offset as usize..(u64::from(w.offset) + w.range) as usize;
        let mut storage = atrium_gir::interp::Buffers::from([(
            (0, 0),
            s.buffers[&w.buffer][extent.clone()].to_vec(),
        )]);
        let records = f.records(storage[&(0, 0)][..HEADER].try_into().unwrap())?;
        for pass in records.chunks_exact(4 * OP_RECORD) {
            let slot = u32::from_le_bytes(pass[4..8].try_into().unwrap()) as usize;
            let [_, x, y, z] = words(&pass[2 * OP_RECORD..2 * OP_RECORD + 16])?;
            atrium_gir::interp::run(&s.programs[slot].1, [x, y, z], &mut storage)
                .map_err(|e| format!("GIR: {e:?}"))?;
        }
        // The title fixture independently checks the final scene. Compare its
        // expected channel order against the exposure plane for every pixel.
        let bytes = &storage[&(0, 0)];
        let planes = bytes
            .get(PIXEL_OFFSET as usize..)
            .ok_or("missing fixture planes")?;
        if planes.len() != 80 * 60 * 32 {
            return Err("wrong fixture plane size".into());
        }
        let (final_plane, intermediate) = planes.split_at(80 * 60 * 16);
        for (last, mid) in final_plane
            .chunks_exact(16)
            .zip(intermediate.chunks_exact(16))
        {
            let [r, g, b, a] = words(mid)?;
            let expected = if self.preserve_channels {
                [r, g, b, a]
            } else {
                [b, g, r, a]
            };
            if words(last)? != expected {
                return Err("intermediate plane differs".into());
            }
        }
        write_job(
            &self.jobs.join(format!("frame-{}", s.frames + 1)),
            &s.programs,
            &records,
            w.va,
            &s.buffers[&w.buffer][extent.clone()],
            bytes,
        )?;
        s.buffers.get_mut(&w.buffer).unwrap()[extent].copy_from_slice(bytes);
        s.frames += 1;
        Ok(true)
    }
}

fn write_job(
    dir: &std::path::Path,
    programs: &[(CodeHeader, atrium_gir::Function, Vec<u8>)],
    records: &[u8],
    scene_va: u64,
    input: &[u8],
    expected: &[u8],
) -> Result<(), String> {
    fn buffer(name: String, va: u64, bytes: u64, init: Vec<u8>, expect: Option<Vec<u8>>) -> Buffer {
        Buffer {
            name,
            va,
            size: bytes.next_multiple_of(4096),
            init,
            expect,
            unordered: None,
        }
    }
    let fence_va = 0x3000_0000;
    let mut bos = vec![
        buffer(
            "scene".into(),
            scene_va,
            input.len() as u64,
            input.to_vec(),
            Some(expected.to_vec()),
        ),
        buffer(
            "fence".into(),
            fence_va,
            4096,
            vec![],
            Some(1u32.to_le_bytes().to_vec()),
        ),
    ];
    let mut codes = Vec::new();
    for (i, (header, _, machine)) in programs.iter().enumerate() {
        let code_va = 0x2000_0000 + i as u64 * 65536;
        bos.push(buffer(
            format!("code{i}"),
            code_va,
            machine.len() as u64,
            machine.clone(),
            None,
        ));
        let scratch_bytes = Rdna4::scratch_bytes(header);
        let scratch_va = (scratch_bytes > 0).then(|| {
            let va = 0x4000_0000 + i as u64 * 0x1000_0000;
            bos.push(buffer(
                format!("scratch{i}"),
                va,
                scratch_bytes,
                vec![],
                None,
            ));
            va
        });
        codes.push(Placed {
            code: *header,
            va: code_va,
            scratch_va,
        });
    }
    let ib = Rdna4::build(
        records,
        &|id| codes.get(id as usize).copied(),
        fence_va,
        true,
    )
    .map_err(|e| format!("F6: {e:?}"))?;
    let dwords = ib.len() as u64 / 4;
    bos.push(buffer(
        "commands".into(),
        0x3100_0000,
        ib.len() as u64,
        ib,
        None,
    ));
    Case {
        name: "retained-colour".into(),
        buffers: bos,
        ib: ("commands".into(), 0, dwords),
        ip: "compute",
    }
    .write_job(dir)
    .map_err(|e| e.to_string())
}

#[test]
#[ignore = "requires the Vulkan loader, Atrium ICD, worker and public fixture"]
fn public_worker_through_atrium_loader() {
    let _ = env_logger::try_init();
    let out = PathBuf::from(env::var_os("FRESCO_NATIVE_RECEIPTS").unwrap());
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fresco-3d/fixtures/extension/check.py");
    let mut command = Command::new("python3");
    command
        .arg(script)
        .arg(env::var_os("FRESCO_RENDERER_WORKER").unwrap())
        .arg(env::var_os("FRESCO_TEST_PUBLIC").unwrap())
        .arg(out.join("workers"));
    run_workers(command, out, &[false; 4], &[0, 1, 2, 2]);
}

#[test]
#[ignore = "requires the native ICD and the signed Opifex fixture"]
fn signed_titles_through_atrium_loader() {
    let out = PathBuf::from(env::var_os("FRESCO_RENDERER_RECEIPTS").unwrap());
    let mut command = Command::new(env::var_os("FRESCO_OPIFEX_TEST").unwrap());
    command.args([
        "renderer_cases::signed_titles_render_their_pinned_implementation",
        "--exact",
        "--ignored",
        "--nocapture",
    ]);
    // Opifex starts public, shared, sibling and private in order, waiting
    // for the first verified frame from each before starting the next.
    run_workers(command, out, &[false, true, true, true], &[2; 4]);
}

fn run_workers(mut command: Command, out: PathBuf, preserve: &[bool], expected_counts: &[usize]) {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("gpu.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = command
        .env("ATRIUM_VK_ICD_SOCKET", &socket)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut sessions = Vec::new();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("loader check timed out");
        }
        match listener.accept() {
            Ok((_, _)) if sessions.len() >= preserve.len() => {
                panic!("unexpected fifth fixture session")
            }
            Ok((stream, _)) => {
                let jobs = out.join(format!("session-{}", sessions.len()));
                let preserve_channels = preserve[sessions.len()];
                sessions.push(thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(45)))
                        .unwrap();
                    let peer = Arc::new(Reference {
                        state: Mutex::default(),
                        jobs,
                        preserve_channels,
                    });
                    let conn = aqueduct::Connection::wrap(stream).unwrap();
                    Session::new(conn, peer.clone()).run().unwrap();
                    let frames = peer.state.lock().unwrap().frames;
                    frames
                }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("test listener: {e}"),
        }
    };
    assert!(status.success());
    let counts: Vec<_> = sessions.into_iter().map(|s| s.join().unwrap()).collect();
    let mut sorted = counts.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, expected_counts);
    fs::write(out.join("session-frames.txt"), format!("{counts:?}\n")).unwrap();
}
