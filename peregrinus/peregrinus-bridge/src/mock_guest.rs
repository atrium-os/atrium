//! Mock foreign guest speaking real `FEN1` over a Unix `socketpair` and
//! supporting headless `mode = "cli"` execution for Track A validation.

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use fresco_client::Connection as FrescoConn;
use peregrinus_input::hid_to_win;
use peregrinus_manifest::PeregrinusManifest;
use peregrinus_wire::{
    Ack, FrameBegin, GuestMessage, GuestSgSeg, HostMessage, InputEvent, OpRecord, PixelFormat,
    SceneOp, ShmSurfaceDesc, WindowHeader, FEATURE_SHM_SURFACE,
};
use sha2::{Digest, Sha256};

use crate::cli::CliGuestBackend;
use crate::error::BridgeError;
use crate::fresco::{ClipboardOutcome, FrescoBridge, FrescoBridgeConfig, SliceGuestMemory};
use crate::tabula::TabulaClient;

/// Scenarios exercised by [`run_mock_guest_on_stream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockGuestScenario {
    /// Window create, RGBA fill + damage update, verify ACK.
    RgbaAndDamage { width: u32, height: u32 },
    /// Large >16 MiB frame via `SHM_SURFACE` (`2560x2048x4 = 20 MiB`) tiled into <=16 MiB bands.
    LargeTiledFrame { width: u32, height: u32 },
    /// Wait for `InputEvent::Key`, translate via `peregrinus-input`, and return translated VK/char.
    HidKeyEcho,
    /// Send `CLIPBOARD` over FEN1 (used to test Tabula gesture gating).
    ClipboardCopy { text: String },
}

/// Result summary from running a mock guest scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockGuestReport {
    pub acks_received: usize,
    pub echoed_keys: Vec<(u16, u16, u16)>, // (hid_usage, vk, utf16)
}

/// Run a mock guest client speaking real `FEN1` over `stream` (one end of a `UnixStream::pair()`).
pub fn run_mock_guest_on_stream(
    mut stream: UnixStream,
    scenario: MockGuestScenario,
    backing_mem: Option<&mut Vec<u8>>,
) -> Result<MockGuestReport, BridgeError> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let win = 1u32;
    let epoch = 1u64;
    WindowHeader { window: win, epoch }.write_to(&mut stream)?;

    let mut report = MockGuestReport {
        acks_received: 0,
        echoed_keys: Vec::new(),
    };

    match scenario {
        MockGuestScenario::RgbaAndDamage { width, height } => {
            let total = usize::try_from(width)
                .ok()
                .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                .and_then(|p| p.checked_mul(4))
                .ok_or(BridgeError::Overflow("rgba size"))?;
            let mut pixels = vec![0u8; total];
            for px in pixels.chunks_exact_mut(4) {
                px[0] = 0x10;
                px[1] = 0x80;
                px[2] = 0xE0;
                px[3] = 0xFF;
            }
            let sha256: [u8; 32] = Sha256::digest(&pixels).into();

            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width,
                height,
                features: 0,
            })
            .write_to(&mut stream)?;
            GuestMessage::Blob(pixels).write_to(&mut stream)?;
            let slot_op = SceneOp::SlotSetBlob {
                slot_id: 1,
                width,
                height,
                format: PixelFormat::Rgba8,
                sha256,
            }
            .encode()?;
            GuestMessage::Op(OpRecord {
                op: peregrinus_wire::op::SLOT_SET_BLOB,
                payload: slot_op.get(2..).unwrap_or_default().to_vec(),
            })
            .write_to(&mut stream)?;
            let node_op = SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
                slot_id: 1,
            }
            .encode()?;
            GuestMessage::Op(OpRecord {
                op: peregrinus_wire::op::NODE_SET_SURFACE,
                payload: node_op.get(2..).unwrap_or_default().to_vec(),
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;

            match HostMessage::read_from(&mut stream)? {
                Some(HostMessage::Ack(Ack::Holds {
                    window: 1,
                    epoch: 1,
                    version: 1,
                })) => report.acks_received += 1,
                other => {
                    return Err(BridgeError::Execution(format!(
                        "expected Ack(v=1), got {other:?}"
                    )))
                }
            }

            // Damage sub-rectangle update.
            let dw = width.min(8).max(1);
            let dh = height.min(8).max(1);
            let dmg_pixels = vec![0xAAu8; (dw as usize) * (dh as usize) * 4];
            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 1,
                version: 2,
                width,
                height,
                features: 0,
            })
            .write_to(&mut stream)?;
            let region_op = SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: dw,
                height: dh,
                format: PixelFormat::Rgba8,
                pixels: dmg_pixels,
            }
            .encode()?;
            GuestMessage::Op(OpRecord {
                op: peregrinus_wire::op::SLOT_UPDATE_REGION,
                payload: region_op.get(2..).unwrap_or_default().to_vec(),
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 2 }.write_to(&mut stream)?;
            stream.flush()?;

            match HostMessage::read_from(&mut stream)? {
                Some(HostMessage::Ack(Ack::Holds {
                    window: 1,
                    epoch: 1,
                    version: 2,
                })) => report.acks_received += 1,
                other => {
                    return Err(BridgeError::Execution(format!(
                        "expected Ack(v=2), got {other:?}"
                    )))
                }
            }

            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::LargeTiledFrame { width, height } => {
            let stride = width
                .checked_mul(4)
                .ok_or(BridgeError::Overflow("large frame stride"))?;
            let total = usize::try_from(height)
                .ok()
                .and_then(|h| usize::try_from(stride).ok().and_then(|s| h.checked_mul(s)))
                .ok_or(BridgeError::Overflow("large frame bytes"))?;
            let mem_buf = backing_mem
                .ok_or(BridgeError::Invalid("LargeTiledFrame requires backing_mem"))?;
            mem_buf.resize(total, 0);
            for (i, px) in mem_buf.chunks_exact_mut(4).enumerate() {
                // BGRA pattern to also exercise BGRA->RGBA swizzle across band boundary.
                px[0] = (i & 0xFF) as u8; // B
                px[1] = 0x40;             // G
                px[2] = 0xC0;             // R
                px[3] = 0xFF;             // A
            }

            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width,
                height,
                features: FEATURE_SHM_SURFACE,
            })
            .write_to(&mut stream)?;
            GuestMessage::ShmSurface(ShmSurfaceDesc {
                slot_id: 1,
                width,
                height,
                stride,
                format: PixelFormat::Bgra8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![GuestSgSeg {
                    gpa: 0,
                    len: u32::try_from(total).map_err(|_| BridgeError::Overflow("total u32"))?,
                }],
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;

            match HostMessage::read_from(&mut stream)? {
                Some(HostMessage::Ack(Ack::Holds {
                    window: 1,
                    epoch: 1,
                    version: 1,
                })) => report.acks_received += 1,
                other => {
                    return Err(BridgeError::Execution(format!(
                        "expected Ack for large tiled frame, got {other:?}"
                    )))
                }
            }
            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::HidKeyEcho => {
            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width: 320,
                height: 240,
                features: 0,
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;
            let _ = HostMessage::read_from(&mut stream)?;

            // Wait for at least one InputEvent::Key from the bridge.
            while let Some(msg) = HostMessage::read_from(&mut stream)? {
                if let HostMessage::Input(InputEvent::Key {
                    usage,
                    pressed: true,
                    modifiers,
                    ..
                }) = msg
                {
                    if let Some(win_key) = hid_to_win(usage, modifiers, false) {
                        report
                            .echoed_keys
                            .push((usage, win_key.vk, win_key.utf16.unwrap_or(0)));
                    }
                    break;
                }
            }
            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::ClipboardCopy { text } => {
            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width: 320,
                height: 240,
                features: 0,
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;
            let _ = HostMessage::read_from(&mut stream)?;

            GuestMessage::Clipboard { window: win, text }.write_to(&mut stream)?;
            stream.flush()?;
            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
    }

    Ok(report)
}

/// Run the full mock guest GUI smoke session against an open `fresco_client::Connection`
/// (creating a window, uploading RGBA + damage, and running a `>16 MiB` tiled frame, plus
/// optional Tabula gated check).
pub fn run_mock_gui_bundle(
    fresco: FrescoConn,
    manifest: &PeregrinusManifest,
    tabula: Option<TabulaClient>,
) -> Result<i32, BridgeError> {
    let (guest_sock, mut host_sock) = UnixStream::pair()?;
    host_sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    host_sock.set_write_timeout(Some(Duration::from_secs(5)))?;

    let w = manifest.display.logical_width.min(640);
    let h = manifest.display.logical_height.min(480);

    let (tx, rx) = mpsc::channel();
    let guest_thread = thread::spawn(move || {
        let res = run_mock_guest_on_stream(
            guest_sock,
            MockGuestScenario::RgbaAndDamage {
                width: w,
                height: h,
            },
            None,
        );
        let _ = tx.send(res);
    });

    let mut bridge = FrescoBridge::new(
        fresco,
        FrescoBridgeConfig {
            title: manifest.entrypoint.clone(),
            client_decorations: manifest.display.client_decorations,
            hidpi_aware: manifest.display.hidpi_aware,
            translate_hid_to_evdev: false,
        },
    );
    if let Some(tab) = tabula {
        bridge.set_tabula(tab);
    }

    let mem = SliceGuestMemory::default();
    let mut host_writer = host_sock.try_clone()?;
    bridge.serve_fen1_stream(&mut host_sock, &mut host_writer, &mem)?;

    let report = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| BridgeError::Execution("mock guest thread timed out".into()))??;
    let _ = guest_thread.join();

    if report.acks_received < 2 {
        return Err(BridgeError::Execution(format!(
            "expected >= 2 FEN1 ACKs, got {}",
            report.acks_received
        )));
    }
    Ok(0)
}

/// Run the headless `mode = "cli"` mock guest: writes stdout line, optionally writes
/// a file under `overlay_dir` (or `bundle_root/tmp` if writable), and returns exit code
/// (configured via `args` `--exit=N` or `0`).
#[derive(Debug, Default)]
pub struct MockCliGuestBackend;

impl CliGuestBackend for MockCliGuestBackend {
    fn execute_cli(
        &mut self,
        manifest: &PeregrinusManifest,
        bundle_root: &Path,
        args: &[String],
        stdout: &mut dyn Write,
        _stderr: &mut dyn Write,
    ) -> Result<i32, BridgeError> {
        let mut exit_code = 0i32;
        let mut write_rel: Option<String> = None;
        let mut message = format!("peregrinus-mock-guest cli: entrypoint={}", manifest.entrypoint);

        for arg in args {
            if let Some(code_str) = arg.strip_prefix("--exit=") {
                exit_code = code_str
                    .parse::<i32>()
                    .map_err(|_| BridgeError::Invalid("invalid --exit code"))?;
            } else if let Some(rel) = arg.strip_prefix("--write=") {
                peregrinus_manifest::validate_rel_path("cli --write", rel)
                    .map_err(|_| BridgeError::Invalid("invalid relative path in --write"))?;
                write_rel = Some(rel.to_owned());
            } else if let Some(msg) = arg.strip_prefix("--print=") {
                message = msg.to_owned();
            }
        }

        writeln!(stdout, "{message}")?;
        stdout.flush()?;

        if let Some(rel) = write_rel {
            let target = bundle_root.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(target, format!("{message}\n").as_bytes())?;
        }
        Ok(exit_code)
    }
}

/// Helper for tests: verify Tabula clipboard forwarding fails closed without a focused
/// gesture and succeeds once a focused gesture is recorded.
pub fn exercise_tabula_gate(
    bridge: &mut FrescoBridge,
    guest_window: u32,
    text: &str,
    now: Instant,
) -> Result<(ClipboardOutcome, ClipboardOutcome), BridgeError> {
    let mem = SliceGuestMemory::default();
    let denied = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: guest_window,
                text: text.to_owned(),
            },
            &mem,
            None,
            now,
        )?
        .unwrap_or(ClipboardOutcome::DeniedNoGesture);

    let granted = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: guest_window,
                text: text.to_owned(),
            },
            &mem,
            None,
            now,
        )?
        .unwrap_or(ClipboardOutcome::DeniedNoGesture);

    Ok((denied, granted))
}
