//! End-to-end socket & adversarial tests for choragusd Game Mode (`docs/spec/game-mode.md` §5, §11).

use choragus::app::{CAP_AUDIO, CAP_GAMEMODE};
use choragus::daemon::{self, Config};
use choragus::gamemode::{recv_msg, send_msg, Reply, Request, MAX_FRAME_BYTES, MIN_TTL_MS};
use choragus::grant::GrantStore;
use lyra_protocol::client::Client;
use lyra_protocol::wire::{self, FromEngine, Role, StreamParams, ToEngine};
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn dir(tag: &str) -> PathBuf {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let d = PathBuf::from(format!("/tmp/cgm-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn me() -> u32 {
    // SAFETY: `getuid()` takes no arguments and cannot fail.
    unsafe { libc::getuid() }
}

fn make_ring_fd(dir: &std::path::Path, stream: u32, capacity_frames: u64, channels: u64) -> OwnedFd {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    {
        let _ = (dir, stream);
        let (cons, fd) = lyra_protocol::ring::Ring::create_anon(capacity_frames, channels, false).unwrap();
        std::mem::forget(cons);
        return fd;
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    {
        let path = dir.join(format!("ring-{stream}.shm"));
        let len = 32usize + (capacity_frames as usize) * (channels as usize) * 4;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _ = std::fs::remove_file(&path);
        let mut hdr = [0u8; 32];
        hdr[0..8].copy_from_slice(&capacity_frames.to_le_bytes());
        hdr[8..16].copy_from_slice(&channels.to_le_bytes());
        f.write_all(&hdr).unwrap();
        f.set_len(len as u64).unwrap();
        OwnedFd::from(f)
    }
}

fn make_clock_fd(dir: &std::path::Path, stream: u32) -> OwnedFd {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    {
        let _ = (dir, stream);
        let (w, cfd) = lyra_protocol::clock::create().unwrap();
        w.publish(&lyra_protocol::clock::Clock {
            state: 1,
            frame: 0,
            heard_ns: 0,
            rate_ppm: 0,
            flush_epoch: 0,
            rate: 48_000,
        });
        std::mem::forget(w);
        return cfd;
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    {
        let path = dir.join(format!("clock-{stream}.shm"));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _ = std::fs::remove_file(&path);
        f.set_len(lyra_protocol::clock::PAGE_LEN as u64).unwrap();
        OwnedFd::from(f)
    }
}

fn fake_lyrad(dir: PathBuf, sock: PathBuf) -> mpsc::Receiver<ToEngine> {
    let l = UnixListener::bind(&sock).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        while let Ok(m) = wire::recv::<_, ToEngine>(&mut c) {
            match &m {
                ToEngine::Open { stream, channels, ring_frames, .. } => {
                    let fd = make_ring_fd(&dir, *stream, *ring_frames, u64::from(*channels));
                    wire::send(&mut c, &FromEngine::Opened { stream: *stream, ring_frames: *ring_frames, latency_ns: 7 }).unwrap();
                    lyra_protocol::fdpass::send_fd(c.as_raw_fd(), fd.as_raw_fd()).unwrap();
                    let cfd = make_clock_fd(&dir, *stream);
                    lyra_protocol::fdpass::send_fd(c.as_raw_fd(), cfd.as_raw_fd()).unwrap();
                }
                _ => {}
            }
            let _ = tx.send(m);
        }
    });
    rx
}

fn next_engine(rx: &mpsc::Receiver<ToEngine>, want: impl Fn(&ToEngine) -> bool) -> ToEngine {
    loop {
        let m = rx.recv_timeout(Duration::from_secs(3)).expect("lyrad got nothing");
        if want(&m) {
            return m;
        }
    }
}

fn start_daemon(
    tag: &str,
    registry: &str,
    grants: &str,
    moderamen_uid: Option<u32>,
) -> (PathBuf, PathBuf, PathBuf, mpsc::Receiver<ToEngine>) {
    let d = dir(tag);
    let lyrad = d.join("lyrad.sock");
    let eng = fake_lyrad(d.clone(), lyrad.clone());
    std::fs::write(d.join("registry"), registry).unwrap();
    let audio_sock = d.join("audio.sock");
    let gm_sock = d.join("audio-gamemode.sock");
    let cfg = Config {
        listeners: vec![
            (audio_sock.to_string_lossy().into(), CAP_AUDIO),
            (gm_sock.to_string_lossy().into(), CAP_GAMEMODE),
        ],
        lyrad: lyrad.to_string_lossy().into(),
        registry: Some(d.join("registry").to_string_lossy().into()),
        policy_base: None,
        grants: GrantStore::parse(grants),
        seat: false,
        seat_path: d.join("seat").to_string_lossy().into(),
        strict: true,
        device_rate: 48_000,
        device_channels: 2,
        period_frames: 128,
        state_dir: None,
        device_driver_uid: None,
        limen_uid: None,
        moderamen_uid,
    };
    std::thread::spawn(move || daemon::run(cfg));
    for _ in 0..200 {
        if audio_sock.exists() && gm_sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (d, audio_sock, gm_sock, eng)
}

#[test]
fn unauthorized_peer_and_oversized_frame_are_refused_on_gamemode_socket() {
    let reg = format!("{} alice org.atrium.game\n", me());
    let (d, _audio_sock, gm_sock, _eng) = start_daemon("unauth", &reg, "org.atrium.game audio\n", Some(me().wrapping_add(1)));

    let mut c = UnixStream::connect(&gm_sock).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let rep: Reply = recv_msg(&mut c).unwrap();
    assert!(matches!(rep, Reply::Denied { .. }), "non-moderamen peer must be denied: {rep:?}");
    // Connection is closed immediately after denial.
    assert!(send_msg(&mut c, &Request::QueryCompanions { owner: "alice".into(), exclude_uid: None }).is_err()
        || recv_msg::<_, Reply>(&mut c).is_err());

    // Oversized frame on an authorized connection is rejected without panicking.
    let (d2, _a2, gm_sock2, _e2) = start_daemon("oversize", &reg, "org.atrium.game audio\n", Some(me()));
    let mut auth = UnixStream::connect(&gm_sock2).unwrap();
    auth.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let huge_hdr = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes();
    assert!(auth.write_all(&huge_hdr).is_ok());
    assert!(recv_msg::<_, Reply>(&mut auth).is_err());
    // Daemon stays alive for a subsequent clean connection.
    let mut clean = UnixStream::connect(&gm_sock2).unwrap();
    send_msg(&mut clean, &Request::QueryCompanions { owner: "alice".into(), exclude_uid: None }).unwrap();
    assert_eq!(
        recv_msg::<_, Reply>(&mut clean).unwrap(),
        Reply::Companions { owner: "alice".into(), companion_uids: vec![] }
    );
    let _ = std::fs::remove_dir_all(d);
    let _ = std::fs::remove_dir_all(d2);
}

#[test]
fn gamemode_socket_anti_ducking_companion_query_and_eof_revert_without_device_reopen() {
    let uid = me();
    let reg = format!("{uid} alice org.atrium.game\n");
    let (d, audio_sock, gm_sock, eng) = start_daemon("e2e", &reg, "org.atrium.game audio\n", Some(uid));

    let mut app = Client::connect(audio_sock.to_str().unwrap(), None).unwrap();
    // Open a Communication stream first (simulating active voice chat) -> visible as companion.
    let comms_stream = app
        .open(StreamParams {
            role: Role::Communication,
            rate: 48_000,
            channels: 2,
            buffer_ms: 50,
            label: "Voice".into(),
        })
        .unwrap();

    // Connect as _moderamen: query companions for alice vs bob (zero cross-user leakage).
    let mut gm = UnixStream::connect(&gm_sock).unwrap();
    gm.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    send_msg(&mut gm, &Request::QueryCompanions { owner: "alice".into(), exclude_uid: None }).unwrap();
    assert_eq!(
        recv_msg::<_, Reply>(&mut gm).unwrap(),
        Reply::Companions { owner: "alice".into(), companion_uids: vec![uid] }
    );
    send_msg(&mut gm, &Request::QueryCompanions { owner: "bob".into(), exclude_uid: None }).unwrap();
    assert_eq!(
        recv_msg::<_, Reply>(&mut gm).unwrap(),
        Reply::Companions { owner: "bob".into(), companion_uids: vec![] }
    );

    // Once the same UID opens a Game stream, it is no longer returned as an audio companion,
    // and baseline policy ducks Game by -18 dB while Communication is active.
    let game_stream = app
        .open(StreamParams {
            role: Role::Game,
            rate: 48_000,
            channels: 2,
            buffer_ms: 50,
            label: "Game".into(),
        })
        .unwrap();
    next_engine(&eng, |m| matches!(m, ToEngine::SetGain { stream, db } if *stream == game_stream.id && (*db + 18.0).abs() < 0.05));
    send_msg(&mut gm, &Request::QueryCompanions { owner: "alice".into(), exclude_uid: None }).unwrap();
    assert_eq!(
        recv_msg::<_, Reply>(&mut gm).unwrap(),
        Reply::Companions { owner: "alice".into(), companion_uids: vec![] }
    );

    // Acquire Game Mode lease for alice/uid with 500ms (clamped up to MIN_TTL_MS = 5000ms) ->
    // tightens client ring target (256 frames), un-ducks game stream back to 0 dB, and never emits SetLayout!
    send_msg(
        &mut gm,
        &Request::AcquireLease {
            lease_id: 99,
            owner: "alice".into(),
            game_uid: uid,
            ttl_ms: 500,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg::<_, Reply>(&mut gm).unwrap(),
        Reply::LeaseOk {
            lease_id: 99,
            expires_in_ms: MIN_TTL_MS,
            affected_streams: 2,
            target_fill_frames: 256,
        }
    );
    next_engine(&eng, |m| matches!(m, ToEngine::SetGain { stream, db } if *stream == game_stream.id && (*db - 0.0).abs() < 0.05));
    // Spatial/HRTF must remain enabled (`true`), never disabled during Game Mode.
    while let Ok(m) = eng.try_recv() {
        assert!(!matches!(m, ToEngine::SetLayout { .. }), "Game Mode must never trigger device layout/reopen");
        assert!(!matches!(m, ToEngine::SetStreamSpatial { stream, on: false } if stream == game_stream.id));
    }

    // Drop _moderamen socket (EOF) -> reverts anti-ducking immediately (-18 dB restored).
    drop(gm);
    next_engine(&eng, |m| matches!(m, ToEngine::SetGain { stream, db } if *stream == game_stream.id && (*db + 18.0).abs() < 0.05));
    drop(comms_stream);
    drop(game_stream);
    let _ = std::fs::remove_dir_all(d);
}
