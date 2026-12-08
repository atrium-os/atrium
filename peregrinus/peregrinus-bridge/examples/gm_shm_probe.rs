//! Wave 7 live guest probe for `peregrinus-bridge` zero-copy sealed SHM slots
//! (`OP_SLOT_SET_SHM = 0x0023` / `EV_SLOT_RELEASED = 0x0029`) on FreeBSD 16 `arm64`.
//!
//! Exercises over a real FreeBSD Unix-domain socket:
//! - Real `memfd_create` + `F_ADD_SEALS` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`)
//!   via `peregrinus_bridge::shm::ShmSlotRing` + `SCM_RIGHTS` (`aqueduct::Connection`)
//! - Receiver extracts fd via `take_fds(1)`, validates `fstat` size + `F_GET_SEALS`
//!   via `SealedShmBuffer::open_sealed`, reads exact RGBA pixels, and emits `EV_SLOT_RELEASED`
//! - Cycles buffers `0..=2` and verifies `ring.on_released(bi, seq)` clears `in_flight`
//! - Rejects unsealed `memfd_create` descriptors AND oversized (`> 96 MiB`) slots cleanly.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use std::os::fd::{FromRawFd, OwnedFd};
#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

use aqueduct::classes::CLASS_DISPLAY;
use aqueduct::envelope::flag;
use aqueduct::Connection;
use fresco_protocol::{
    control, decode, encode, SlotKind, SlotReleasedEvent, SlotSetShmPayload, TextureDesc,
    TextureFormat,
};
use peregrinus_bridge::pixel::{TextureBudget, MAX_TEXTURE_BYTES};
use peregrinus_bridge::shm::{validate_shm_fd_metadata, SealedShmBuffer, ShmSlotRing};

fn rec(work_dir: &Path, name: &str, ok: bool, msg: &str) {
    let path = work_dir.join("results.tsv");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let clean = msg.replace(['\n', '\r', '\t'], " ");
        let _ = writeln!(f, "CHECK\t{name}\t{}\t{clean}", if ok { 0 } else { 1 });
    }
}

fn unsealed_memfd(len: usize) -> io::Result<OwnedFd> {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    {
        // SAFETY: static NUL-terminated name; `MFD_ALLOW_SEALING` without adding seals.
        let fd = unsafe {
            libc::memfd_create(
                c"unsealed-slot".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh owned descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: resize fresh memfd to `len`.
        if unsafe { libc::ftruncate(owned.as_raw_fd(), len as libc::off_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    {
        let _ = len;
        Err(io::Error::new(io::ErrorKind::Unsupported, "memfd requires FreeBSD/Linux"))
    }
}

fn run_shm_receiver(listener: UnixListener, expected_frames: Vec<Vec<u8>>) -> Result<usize, String> {
    let (stream, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let mut conn = Connection::wrap(stream).map_err(|e| format!("wrap: {e}"))?;
    let mut verified_frames = 0usize;

    loop {
        let msg = match conn.recv_message() {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("recv: {e}")),
        };
        if msg.op != control::OP_SLOT_SET_SHM {
            return Err(format!("unexpected op {:#x}", msg.op));
        }
        let mut fds = conn
            .take_fds(1)
            .ok_or_else(|| "missing SCM_RIGHTS fd".to_string())?;
        let fd = fds.remove(0);
        let p: SlotSetShmPayload =
            decode(&msg.payload).map_err(|e| format!("decode payload: {e}"))?;

        let SlotKind::Texture(desc) = p.kind;
        let expected_len = u64::from(desc.width)
            .checked_mul(u64::from(desc.height))
            .and_then(|px| px.checked_mul(4))
            .unwrap_or(0);

        if p.byte_len == 0
            || p.byte_len > MAX_TEXTURE_BYTES
            || expected_len != p.byte_len
            || validate_shm_fd_metadata(p.byte_len, expected_len, 0).is_ok()
        {
            // Expected fast fail path before mapping oversized slots.
        }
        if p.byte_len > MAX_TEXTURE_BYTES || expected_len != p.byte_len {
            let err_pl = b"oversized shm slot".to_vec();
            let _ = conn.send_message(CLASS_DISPLAY, control::OP_SLOT_SET_SHM, flag::IS_RESPONSE, &err_pl);
            continue;
        }
        let len_usize = usize::try_from(p.byte_len).map_err(|_| "len usize".to_string())?;
        match SealedShmBuffer::open_sealed(fd, len_usize) {
            Ok(mapped) => {
                let want = expected_frames
                    .get(verified_frames)
                    .ok_or_else(|| "extra valid frame".to_string())?;
                if mapped.as_slice() != want.as_slice() {
                    return Err(format!("pixel mismatch at frame {verified_frames}"));
                }
                verified_frames += 1;
                let ev = SlotReleasedEvent {
                    window_id: u32::from(msg.flags),
                    slot_id: p.slot_id,
                    buffer_index: p.buffer_index,
                    seq: p.seq,
                };
                let pl = encode(&ev).map_err(|e| format!("encode release: {e}"))?;
                conn.send_message(CLASS_DISPLAY, control::EV_SLOT_RELEASED, flag::ASYNC_EVENT, &pl)
                    .map_err(|e| format!("send release: {e}"))?;
            }
            Err(_) => {
                let err_pl = b"unsealed shm fd rejected".to_vec();
                let _ = conn.send_message(CLASS_DISPLAY, control::OP_SLOT_SET_SHM, flag::IS_RESPONSE, &err_pl);
            }
        }
    }
    Ok(verified_frames)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let work_dir = Path::new(args.get(1).map(String::as_str).unwrap_or("/opt/gm-av-shm"));
    let sock_path = work_dir.join("peregrinus-shm.sock");
    let _ = fs::remove_file(&sock_path);

    let (w, h) = (64u32, 64u32);
    let frame_bytes = (w * h * 4) as usize;
    let frames: Vec<Vec<u8>> = (0..3u8)
        .map(|idx| {
            (0..frame_bytes)
                .map(|b| idx.wrapping_mul(53).wrapping_add((b & 0xff) as u8))
                .collect()
        })
        .collect();

    let listener = UnixListener::bind(&sock_path).expect("bind shm sock");
    let want_frames = frames.clone();
    let srv_h = std::thread::spawn(move || run_shm_receiver(listener, want_frames));

    let stream = UnixStream::connect(&sock_path).expect("connect shm sock");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let mut client = Connection::wrap(stream).expect("wrap client");

    let mut budget = TextureBudget::default();
    let mut ring =
        ShmSlotRing::allocate(&mut budget, 1, 1, 10, 100, w, h, 3).expect("allocate ring");
    let ring_seals_ok = ring.buffer_count() == 3 && ring.total_bytes() == (frame_bytes * 3) as u64;

    // Negative budget guard on > 96 MiB ring
    let mut oversized_budget = TextureBudget::default();
    let oversized_alloc_rejected =
        ShmSlotRing::allocate(&mut oversized_budget, 2, 1, 11, 101, 5000, 5000, 3).is_err();

    let mut releases_ok = true;
    for rgba in &frames {
        let (bi, seq, raw_fd) = ring.write_next(rgba).expect("write_next");
        let pl = SlotSetShmPayload {
            slot_id: ring.fresco_slot_id,
            buffer_index: bi,
            seq,
            kind: SlotKind::Texture(TextureDesc {
                width: w,
                height: h,
                format: TextureFormat::Rgba8UnormSrgb,
            }),
            byte_len: ring.frame_bytes,
            damage: Some([0, 0, w, h]),
        };
        let bytes = encode(&pl).expect("encode slot_set_shm");
        client
            .send_message_with_fds(CLASS_DISPLAY, control::OP_SLOT_SET_SHM, 1, &bytes, &[raw_fd])
            .expect("send OP_SLOT_SET_SHM");

        let ev_msg = client.recv_message().expect("recv EV_SLOT_RELEASED");
        if ev_msg.op != control::EV_SLOT_RELEASED {
            releases_ok = false;
            break;
        }
        let rel: SlotReleasedEvent = decode(&ev_msg.payload).expect("decode release");
        if rel.slot_id != 10
            || rel.buffer_index != bi
            || rel.seq != seq
            || !ring.on_released(rel.buffer_index, rel.seq)
            || ring.in_flight_count() != 0
        {
            releases_ok = false;
            break;
        }
    }

    // Negative 1 over live wire: unsealed memfd_create without F_ADD_SEALS -> rejected
    let unsealed = unsealed_memfd(frame_bytes).expect("unsealed_memfd");
    let unsealed_pl = SlotSetShmPayload {
        slot_id: 10,
        buffer_index: 0,
        seq: 99,
        kind: SlotKind::Texture(TextureDesc {
            width: w,
            height: h,
            format: TextureFormat::Rgba8UnormSrgb,
        }),
        byte_len: frame_bytes as u64,
        damage: None,
    };
    client
        .send_message_with_fds(
            CLASS_DISPLAY,
            control::OP_SLOT_SET_SHM,
            1,
            &encode(&unsealed_pl).unwrap(),
            &[unsealed.as_raw_fd()],
        )
        .expect("send unsealed");
    let unsealed_rep = client.recv_message().expect("recv unsealed rejection");
    let unsealed_rejected =
        unsealed_rep.op == control::OP_SLOT_SET_SHM && (unsealed_rep.flags & flag::IS_RESPONSE) != 0;

    // Negative 2 over live wire: > 96 MiB declared byte_len -> rejected before mapping
    let big_fd = unsealed_memfd(4096).expect("big marker fd");
    let big_pl = SlotSetShmPayload {
        slot_id: 10,
        buffer_index: 1,
        seq: 100,
        kind: SlotKind::Texture(TextureDesc {
            width: 5000,
            height: 5000,
            format: TextureFormat::Rgba8UnormSrgb,
        }),
        byte_len: MAX_TEXTURE_BYTES + 4,
        damage: None,
    };
    client
        .send_message_with_fds(
            CLASS_DISPLAY,
            control::OP_SLOT_SET_SHM,
            1,
            &encode(&big_pl).unwrap(),
            &[big_fd.as_raw_fd()],
        )
        .expect("send oversized");
    let big_rep = client.recv_message().expect("recv oversized rejection");
    let big_rejected =
        big_rep.op == control::OP_SLOT_SET_SHM && (big_rep.flags & flag::IS_RESPONSE) != 0;

    drop(client);
    let srv_res = srv_h.join().expect("join shm receiver");
    let srv_ok = matches!(srv_res, Ok(3));

    let passed = ring_seals_ok
        && oversized_alloc_rejected
        && releases_ok
        && unsealed_rejected
        && big_rejected
        && srv_ok;
    rec(
        work_dir,
        "peregrinus_sealed_memfd_op_slot_set_shm_and_ev_slot_released",
        passed,
        &format!(
            "ring={ring_seals_ok} releases={releases_ok} srv={srv_res:?} unsealed_rej={unsealed_rejected} big_rej=({oversized_alloc_rejected},{big_rejected})"
        ),
    );

    let _ = File::create(work_dir.join("shm.done"));
}
