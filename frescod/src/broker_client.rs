//! `frescod` client for `atrium-gpu-brokerd` (`docs/spec/gpu-brokerd.md` §3.2).
//!
//! `frescod` has NO `/dev/atrium-gpu0` in `[atrium_display=23]`. At startup
//! (and for F6 app-GPU contexts), it connects to
//! `/var/run/atrium/gpu-broker-compositor/compositor.sock` using the `AGBP` v1
//! wire framing and receives a minted GPU client descriptor via `SCM_RIGHTS`:
//!
//! - `OP_MINT_COMPOSITOR` (`0x0101`): bounded `1.5 s` retry backoff
//!   (`50, 100, 200, 400, 750 ms`) so `frescod` handles parallel boot with
//!   `atrium-gpu-brokerd` without a hard `after` dependency (R2-H1) and falls
//!   back cleanly to `/dev/atrium-bootfb0` if the broker never comes up.
//! - `OP_MINT_F6_CLIENT` (`0x0102`): mints a per-caller-UID non-compositor
//!   client descriptor for F6 app-GPU sessions.

use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use atrium_gpu::amd::Gpu;

/// Default socket path inside `frescod`'s jail (mounted from host).
pub const DEFAULT_BROKER_COMPOSITOR_SOCK: &str =
    "/var/run/atrium/gpu-broker-compositor/compositor.sock";

const AGBP_MAGIC: [u8; 4] = *b"AGBP";
const AGBP_VERSION: u16 = 1;
const AGBP_HEADER_LEN: usize = 12;
const MAX_FRAME_BYTES: usize = 16 * 1024;

const OP_ERROR: u16 = 0x0002;
const OP_MINT_COMPOSITOR: u16 = 0x0101;
const OP_MINT_F6_CLIENT: u16 = 0x0102;
const OP_MINT_OK: u16 = 0x0104;

/// Bounded `1.5 s` compositor-startup backoff schedule (spec §3.2.2).
pub const COMPOSITOR_BACKOFF_MS: &[u64] = &[50, 100, 200, 400, 750];

const IO_TIMEOUT: Duration = Duration::from_secs(2);

pub fn broker_socket_path() -> PathBuf {
    std::env::var("FRESCOD_GPU_BROKER_SOCK")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BROKER_COMPOSITOR_SOCK))
}

fn write_agbp_frame<W: Write>(w: &mut W, opcode: u16, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "AGBP frame exceeds 16 KiB",
        ));
    }
    let mut hdr = [0u8; AGBP_HEADER_LEN];
    hdr[0..4].copy_from_slice(&AGBP_MAGIC);
    hdr[4..6].copy_from_slice(&AGBP_VERSION.to_le_bytes());
    hdr[6..8].copy_from_slice(&opcode.to_le_bytes());
    hdr[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()
}

fn read_agbp_frame<R: Read>(r: &mut R) -> io::Result<(u16, Vec<u8>)> {
    let mut hdr = [0u8; AGBP_HEADER_LEN];
    r.read_exact(&mut hdr)?;
    if hdr[0..4] != AGBP_MAGIC {
        return Err(io::Error::new(ErrorKind::InvalidData, "bad AGBP magic"));
    }
    let ver = u16::from_le_bytes([hdr[4], hdr[5]]);
    if ver != AGBP_VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported AGBP version {ver}"),
        ));
    }
    let opcode = u16::from_le_bytes([hdr[6], hdr[7]]);
    let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("AGBP reply {len} exceeds {MAX_FRAME_BYTES}"),
        ));
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut body)?;
    }
    Ok((opcode, body))
}

fn request_minted_fd(sock_path: &Path, opcode: u16, payload: &[u8]) -> io::Result<OwnedFd> {
    let mut stream = UnixStream::connect(sock_path)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    write_agbp_frame(&mut stream, opcode, payload)?;
    let (reply_op, body) = read_agbp_frame(&mut stream)?;
    match reply_op {
        OP_MINT_OK => {
            let owned = atrium_fdpass::recv_fd(stream.as_raw_fd())?;
            Ok(owned)
        }
        OP_ERROR => {
            let text = String::from_utf8_lossy(&body);
            // `ERR_BUSY` (code 3) can occur briefly during rapid compositor restart;
            // surface as `WouldBlock` so the bounded backoff retries cleanly.
            let kind = if text.contains("\"code\":3") {
                ErrorKind::WouldBlock
            } else {
                ErrorKind::PermissionDenied
            };
            Err(io::Error::new(
                kind,
                format!("gpu-brokerd refused request: {text}"),
            ))
        }
        other => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unexpected AGBP reply opcode 0x{other:04x}"),
        )),
    }
}

/// Request `frescod`'s compositor GPU client descriptor (`ATRIUM_GPU_CLIENT_COMPOSITOR`)
/// from `atrium-gpu-brokerd`, retrying over the bounded `1.5 s` backoff window
/// (`50, 100, 200, 400, 750 ms`) so boot ordering is never a hard cycle.
pub fn mint_compositor_gpu_at(sock_path: &Path, backoff_ms: &[u64]) -> io::Result<Gpu> {
    let mut last_err: Option<io::Error> = None;
    for attempt in 0..=backoff_ms.len() {
        match request_minted_fd(sock_path, OP_MINT_COMPOSITOR, br#"{"gpu_index":0}"#) {
            Ok(fd) => return Ok(Gpu::from_owned_fd(fd)),
            Err(e) => {
                // Only retry transient connect/availability failures; hard
                // policy denials fail immediately.
                let transient = matches!(
                    e.kind(),
                    ErrorKind::NotFound
                        | ErrorKind::ConnectionRefused
                        | ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::TimedOut
                        | ErrorKind::WouldBlock
                        | ErrorKind::UnexpectedEof
                );
                last_err = Some(e);
                if !transient || attempt >= backoff_ms.len() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(backoff_ms[attempt]));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("gpu-brokerd compositor mint failed")))
}

/// Mint `frescod`'s compositor GPU client fd using default socket and backoff.
pub fn mint_compositor_gpu() -> io::Result<Gpu> {
    let path = broker_socket_path();
    mint_compositor_gpu_at(&path, COMPOSITOR_BACKOFF_MS)
}

/// Mint a per-caller non-compositor GPU client fd for an F6 app-GPU context.
/// Passes `app_jid: 0` so `gpu-brokerd` resolves the authoritative jid from
/// `portcullisd`'s live `InstanceSnapshot` by `app_uid`.
pub fn mint_f6_client(uid: u32) -> io::Result<Gpu> {
    let path = broker_socket_path();
    let body = format!("{{\"app_uid\":{uid},\"app_jid\":0}}");
    let fd = request_minted_fd(&path, OP_MINT_F6_CLIENT, body.as_bytes())?;
    Ok(Gpu::from_owned_fd(fd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn backoff_total_is_1500ms() {
        let sum: u64 = COMPOSITOR_BACKOFF_MS.iter().sum();
        assert_eq!(sum, 1_500);
    }

    #[test]
    fn mint_compositor_receives_fd_over_agbp_v1() {
        let dir = std::env::temp_dir().join(format!("frescod-broker-client-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("compositor.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let (op, body) = read_agbp_frame(&mut conn).unwrap();
            assert_eq!(op, OP_MINT_COMPOSITOR);
            assert_eq!(body, br#"{"gpu_index":0}"#);
            write_agbp_frame(
                &mut conn,
                OP_MINT_OK,
                br#"{"gpu_index":0,"proven_isolation":true,"isa_name":"gfx1201"}"#,
            )
            .unwrap();
            let null_f = std::fs::File::open("/dev/null").unwrap();
            atrium_fdpass::send_fd(conn.as_raw_fd(), null_f.as_raw_fd()).unwrap();
        });

        let fd = request_minted_fd(&sock, OP_MINT_COMPOSITOR, br#"{"gpu_index":0}"#).unwrap();
        assert!(fd.as_raw_fd() >= 0);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_broker_fails_after_bounded_backoff() {
        let missing = PathBuf::from("/tmp/frescod-nonexistent-broker-sock-test.sock");
        let err = match mint_compositor_gpu_at(&missing, &[5, 10]) {
            Ok(_) => panic!("expected missing broker socket to fail"),
            Err(e) => e,
        };
        assert!(matches!(err.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused));
    }
}
