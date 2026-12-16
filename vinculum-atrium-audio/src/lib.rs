//! Atrium's external-device adapter. The portable A2DP/AVRCP profile lives in Vinculum.

#![deny(clippy::undocumented_unsafe_blocks)]

use lyra_protocol::client::{Announce, Device, Media};
use lyra_protocol::device::{DeviceState, STATE_STREAMING};
use lyra_protocol::wire::{MediaAction, OutputKind};
use std::time::{Duration, Instant};
use std::{io, os::fd::AsRawFd};
use vinculum_audio::avrcp::{self, AvctpChannel};
use vinculum_audio::{Channels, Stream};

/// Boundary for forwarding validated AVRCP pass-through controls to Choragus's
/// `media-control` socket (`ToMedia::Control`).
pub trait MediaSink {
    fn control(&mut self, action: MediaAction) -> io::Result<()>;
}

impl MediaSink for Media {
    fn control(&mut self, action: MediaAction) -> io::Result<()> {
        Media::control(self, action)
    }
}

/// Map a validated AVRCP pass-through action to Lyra's media-control action.
pub fn media_action(action: avrcp::Action) -> MediaAction {
    match action {
        avrcp::Action::Play => MediaAction::Play,
        avrcp::Action::Pause => MediaAction::Pause,
        avrcp::Action::Stop => MediaAction::Stop,
        avrcp::Action::Next => MediaAction::Next,
        avrcp::Action::Previous => MediaAction::Previous,
    }
}

/// Saturating initial announcement delay combining baseline, sink report, and one packet.
pub(crate) fn initial_delay_frames(
    downstream_delay: u32,
    reported_frames: u32,
    packet_frames: usize,
) -> u32 {
    downstream_delay
        .saturating_add(reported_frames)
        .saturating_add(u32::try_from(packet_frames).unwrap_or(u32::MAX))
}

/// Checked stereo sample buffer length (`frames * 2`).
pub(crate) fn checked_stereo_sample_len(frames: usize) -> Option<usize> {
    frames.checked_mul(2)
}

/// Checked nanosecond duration for `frames` at sample `rate`; rejects zero rate or `u64` overflow.
pub(crate) fn checked_frame_duration_ns(frames: u64, rate: u32) -> Option<u64> {
    if rate == 0 {
        return None;
    }
    let ns = u128::from(frames).checked_mul(1_000_000_000)? / u128::from(rate);
    u64::try_from(ns).ok()
}

pub struct Output<C> {
    device: Device,
    stream: Stream<C>,
    avrcp: avrcp::Target,
    media: Option<Box<dyn MediaSink>>,
    pcm: Vec<f32>,
    epoch: Instant,
    played: u64,
    underruns: u32,
    base_delay: u32,
}

impl<C: Channels> Output<C> {
    /// Announce only after the sink accepts Start. `downstream_delay` is the
    /// local baseline estimate beyond the current packet (in negotiated-rate
    /// sample frames); any sink delay reported via `AVDTP_DELAYREPORT` is added
    /// dynamically on top of it.
    pub fn connect(
        socket: &str,
        id: u64,
        name: String,
        kind: OutputKind,
        mut stream: Stream<C>,
        downstream_delay: u32,
    ) -> io::Result<Self> {
        // Drain any initial AVDTP_DELAYREPORT before announcing to Lyra.
        if let Some(tenths_ms) = stream.poll_signalling()?.or_else(|| stream.delay_tenths_ms()) {
            eprintln!(
                "vinculum-audio: delay report {tenths_ms} tenths-ms ({} frames)",
                stream.reported_delay_frames()
            );
        }
        let frames = stream.pcm_frames();
        let reported = stream.reported_delay_frames();
        let pcm_len = checked_stereo_sample_len(frames).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "stereo PCM buffer overflow")
        })?;
        let device = Device::connect(
            socket,
            &Announce {
                persistent_id: id,
                name,
                kind,
                rate: stream.rate(),
                channels: 2,
                hw_volume: false,
                initial_delay_frames: initial_delay_frames(downstream_delay, reported, frames),
            },
        )?;
        Ok(Self {
            device,
            stream,
            avrcp: avrcp::Target::new(),
            media: None,
            pcm: vec![0.0; pcm_len],
            epoch: Instant::now(),
            played: 0,
            underruns: 0,
            base_delay: downstream_delay,
        })
    }

    pub fn with_media(mut self, media: impl MediaSink + 'static) -> Self {
        self.media = Some(Box::new(media));
        self
    }

    pub fn set_media(&mut self, media: Option<Box<dyn MediaSink>>) {
        self.media = media;
    }

    /// Current downstream delay beyond the active packet, combining the local
    /// baseline delay and the latest validated `AVDTP_DELAYREPORT`.
    pub fn downstream_delay_frames(&self) -> u32 {
        self.base_delay
            .saturating_add(self.stream.reported_delay_frames())
    }

    pub fn stream(&self) -> &Stream<C> {
        &self.stream
    }

    pub fn stream_mut(&mut self) -> &mut Stream<C> {
        &mut self.stream
    }

    /// Each read is on the system clock. Pad a short read with silence,
    /// process incoming AVDTP delay reports, and publish the updated delay
    /// and consumed position to Lyra's device page.
    pub fn pump(&mut self) -> io::Result<()> {
        let rate = self.stream.rate();
        let frames = self.stream.pcm_frames() as u64;
        let duration = |n: u64| Duration::from_nanos(checked_frame_duration_ns(n, rate).unwrap_or(0));
        let deadline = self.epoch + duration(self.played);
        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        } else if now - deadline > duration(frames) {
            self.epoch = now;
            self.played = 0;
        }

        // Choragus owns the route. Drop the radio session if it disappears,
        // even though the ring mapping remains readable after its owner exits.
        let mut fd = libc::pollfd {
            fd: self.device.socket().as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: fd is a single initialized pollfd with a live socket.
        if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if fd.revents != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Choragus disconnected",
            ));
        }

        // Pick up any incoming AVDTP_DELAYREPORT before publishing this tick's page.
        if let Some(tenths_ms) = self.stream.poll_signalling()? {
            eprintln!(
                "vinculum-audio: delay report {tenths_ms} tenths-ms ({} frames)",
                self.stream.reported_delay_frames()
            );
        }

        self.pcm.fill(0.0);
        let read = self.device.ring.read(&mut self.pcm);
        if read < frames {
            self.underruns = self.underruns.saturating_add(1);
        }
        self.stream.send(&self.pcm)?;
        // Stamp after encoding and handing the media packet to L2CAP so SBC
        // encode time is accounted for before AVDTP_DELAYREPORT's sink delay.
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is initialized and writable for the duration of the call.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.device.page.publish(&DeviceState {
            state: STATE_STREAMING,
            rate,
            underruns: self.underruns,
            delay_frames: self
                .downstream_delay_frames()
                .saturating_add(u32::try_from(read).unwrap_or(u32::MAX)),
            at_ns: u64::try_from(ts.tv_sec)
                .unwrap_or(0)
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::try_from(ts.tv_nsec).unwrap_or(0)),
            consumed: self.device.ring.consumed(),
        });
        // Answer any delay report that arrived while encoding/sending.
        if let Some(tenths_ms) = self.stream.poll_signalling()? {
            eprintln!(
                "vinculum-audio: delay report {tenths_ms} tenths-ms ({} frames)",
                self.stream.reported_delay_frames()
            );
        }
        self.played = self.played.saturating_add(frames);
        Ok(())
    }

    pub fn close(mut self) -> io::Result<()> {
        let close = self.stream.close();
        self.device.gone()?;
        close
    }
}

impl<C: Channels + AvctpChannel> Output<C> {
    /// Drain pending AVCTP/AVRCP pass-through commands, reply to each, and
    /// dispatch Play/Pause/transport presses to the attached media-control sink.
    pub fn poll_avctp(&mut self) -> io::Result<usize> {
        let actions = self.avrcp.poll(self.stream.channels_mut())?;
        for action in &actions {
            eprintln!("vinculum-audio: avrcp action {action:?}");
            if let Some(media) = self.media.as_mut() {
                media.control(media_action(*action))?;
            }
        }
        Ok(actions.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_protocol::{
        device::{self, DeviceReader},
        fdpass,
        ring::Ring,
        wire::{self, FromDevice, FromMedia, ToDevice, ToMedia, MAX_DEVICE_DELAY_S},
    };
    use std::collections::VecDeque;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use vinculum_audio::{delay_tenths_ms_to_frames, MAX_DELAY_TENTHS_MS, MAX_SDU};

    struct SharedPeer {
        sig_inbox: VecDeque<Vec<u8>>,
        sig_sent: Vec<Vec<u8>>,
        avctp_inbox: VecDeque<Vec<u8>>,
        avctp_sent: Vec<Vec<u8>>,
        media_sent: Vec<(i64, Vec<u8>)>,
        interleave_on_open: Vec<Vec<u8>>,
    }

    #[derive(Clone)]
    struct MockChannels(Arc<Mutex<SharedPeer>>);

    impl MockChannels {
        fn new(initial_delay_tenths_ms: Option<u16>) -> Self {
            let mut interleave = Vec::new();
            if let Some(d) = initial_delay_tenths_ms {
                interleave.push(delay_report_cmd(5, 1, d));
            }
            Self(Arc::new(Mutex::new(SharedPeer {
                sig_inbox: VecDeque::new(),
                sig_sent: Vec::new(),
                avctp_inbox: VecDeque::new(),
                avctp_sent: Vec::new(),
                media_sent: Vec::new(),
                interleave_on_open: interleave,
            })))
        }

        fn push_delay_report(&self, label: u8, tenths_ms: u16) {
            self.0
                .lock()
                .unwrap()
                .sig_inbox
                .push_back(delay_report_cmd(label, 1, tenths_ms));
        }

        fn push_avctp(&self, pdu: Vec<u8>) {
            self.0.lock().unwrap().avctp_inbox.push_back(pdu);
        }
    }

    fn delay_report_cmd(label: u8, acp_seid: u8, tenths_ms: u16) -> Vec<u8> {
        let [msb, lsb] = tenths_ms.to_be_bytes();
        vec![label << 4, 0x0D, acp_seid << 2, msb, lsb]
    }

    fn monotonic_ns() -> i64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is initialized and writable for the duration of the call.
        assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) }, 0);
        ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
    }

    impl Channels for MockChannels {
        fn send_signal(&mut self, packet: &[u8]) -> io::Result<()> {
            let mut g = self.0.lock().unwrap();
            g.sig_sent.push(packet.to_vec());
            if packet[0] & 0x03 != 0 {
                return Ok(());
            }
            if packet[1] == 0x06 {
                let queued: Vec<_> = g.interleave_on_open.drain(..).collect();
                for pkt in queued {
                    g.sig_inbox.push_back(pkt);
                }
            }
            let mut reply = vec![packet[0] | 2, packet[1]];
            match packet[1] {
                0x01 => reply.extend_from_slice(&[4, 8]), // SEID 1, audio sink
                // 48 kHz joint stereo SBC + Delay Reporting (0x08, 0x00)
                0x0C | 0x02 => {
                    reply.extend_from_slice(&[1, 0, 7, 6, 0, 0, 0x11, 0x15, 2, 51, 8, 0])
                }
                _ => {}
            }
            g.sig_inbox.push_back(reply);
            Ok(())
        }

        fn recv_signal(&mut self, reply: &mut [u8; MAX_SDU]) -> io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            let next = g
                .sig_inbox
                .pop_front()
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "no reply"))?;
            reply[..next.len()].copy_from_slice(&next);
            Ok(next.len())
        }

        fn try_recv_signal(&mut self, buf: &mut [u8; MAX_SDU]) -> io::Result<Option<usize>> {
            let mut g = self.0.lock().unwrap();
            let Some(next) = g.sig_inbox.pop_front() else {
                return Ok(None);
            };
            buf[..next.len()].copy_from_slice(&next);
            Ok(Some(next.len()))
        }

        fn open_media(&mut self) -> io::Result<u16> {
            Ok(672)
        }

        fn send_media(&mut self, packet: &[u8]) -> io::Result<()> {
            self.0
                .lock()
                .unwrap()
                .media_sent
                .push((monotonic_ns(), packet.to_vec()));
            Ok(())
        }

        fn close_media(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AvctpChannel for MockChannels {
        fn try_recv_avctp(&mut self, buf: &mut [u8; avrcp::MAX_AVCTP_SDU]) -> io::Result<Option<usize>> {
            let mut g = self.0.lock().unwrap();
            let Some(next) = g.avctp_inbox.pop_front() else {
                return Ok(None);
            };
            buf[..next.len()].copy_from_slice(&next);
            Ok(Some(next.len()))
        }

        fn send_avctp(&mut self, packet: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().avctp_sent.push(packet.to_vec());
            Ok(())
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn make_ring(capacity: u64) -> io::Result<(Ring, OwnedFd)> {
        Ring::create_anon(capacity, 2, true)
    }

    #[cfg(target_os = "macos")]
    fn make_ring(capacity: u64) -> io::Result<(Ring, OwnedFd)> {
        let mut file = tempfile::tempfile()?;
        for word in [capacity, 2, 0, 0] {
            file.write_all(&word.to_ne_bytes())?;
        }
        file.set_len(32 + capacity * 2 * 4)?;
        Ok((Ring::from_fd(file.try_clone()?.into(), true)?, file.into()))
    }

    #[cfg(not(target_os = "macos"))]
    fn make_page() -> io::Result<(DeviceReader, OwnedFd)> {
        device::create()
    }

    #[cfg(target_os = "macos")]
    fn make_page() -> io::Result<(DeviceReader, OwnedFd)> {
        let file = tempfile::tempfile()?;
        file.set_len(device::PAGE_LEN as u64)?;
        let fd: OwnedFd = file.into();
        Ok((DeviceReader::from_fd(&fd)?, fd))
    }

    /// Spawn a local audio-device fixture speaking the real `lyra-protocol` wire.
    /// Returns the socket path, producer ring, device-page reader, and a handle
    /// yielding the `Announce` message received.
    fn spawn_device_fixture(
        capacity: u64,
    ) -> (
        tempfile::TempDir,
        String,
        Ring,
        DeviceReader,
        std::thread::JoinHandle<io::Result<ToDevice>>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("audio-device.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (ring, ring_fd) = make_ring(capacity).unwrap();
        let (page, page_fd) = make_page().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept()?;
            sock.set_read_timeout(Some(Duration::from_secs(5)))?;
            assert_eq!(
                wire::recv::<_, ToDevice>(&mut sock)?,
                ToDevice::Hello {
                    version: wire::VERSION
                }
            );
            wire::send(&mut sock, &FromDevice::Welcome)?;
            let announce = wire::recv::<_, ToDevice>(&mut sock)?;
            wire::send(
                &mut sock,
                &FromDevice::Ready {
                    device: 1,
                    ring_frames: capacity,
                },
            )?;
            fdpass::send_fd(sock.as_raw_fd(), ring_fd.as_raw_fd())?;
            fdpass::send_fd(sock.as_raw_fd(), page_fd.as_raw_fd())?;
            assert_eq!(wire::recv::<_, ToDevice>(&mut sock)?, ToDevice::Gone);
            Ok(announce)
        });
        (tmp, path.to_str().unwrap().to_string(), ring, page, handle)
    }

    /// Lyra's exact `device_heard` equation (`lyra-external-device.md` §4,
    /// `lyra/src/server.rs:device_heard`).
    fn lyra_device_heard(now: i64, p: DeviceState, consumed: u64) -> u64 {
        const MAX_PAGE_AGE_NS: i64 = 50_000_000;
        let max_delay = p.rate * MAX_DEVICE_DELAY_S;
        let delay = p.delay_frames.min(max_delay) as i64;
        let age = now - p.at_ns as i64;
        let heard = if p.at_ns != 0 && (0..=MAX_PAGE_AGE_NS).contains(&age) && p.consumed <= consumed
        {
            p.consumed as i64 - delay + (age as i128 * p.rate as i128 / 1_000_000_000) as i64
        } else {
            consumed as i64 - delay
        };
        heard.clamp(0, consumed as i64) as u64
    }

    /// Predict when `frame` will be heard from Lyra's clock page model:
    /// `now + (frame - heard_now) / rate`.
    fn lyra_predicted_heard_ns(now: i64, p: DeviceState, consumed: u64, frame: u64) -> i64 {
        let heard_now = lyra_device_heard(now, p, consumed) as i64;
        now + ((frame as i128 - heard_now as i128) * 1_000_000_000 / i128::from(p.rate)) as i64
    }

    #[test]
    fn dynamic_avdtp_delay_reports_update_lyra_device_page_and_reject_out_of_bounds() {
        let peer = MockChannels::new(Some(1500)); // 150.0 ms initial report -> 7200 frames at 48 kHz
        let stream = Stream::start(peer.clone()).unwrap();
        let frames = stream.pcm_frames();
        let (_tmp, sock, ring, page, fixture) = spawn_device_fixture(32768);

        let mut output =
            Output::connect(&sock, 7, "Delay Sink".into(), OutputKind::Headphones, stream, 0)
                .unwrap();

        // Prime ring with enough silence for 4 packets.
        ring.write(&vec![0.0f32; frames * 4 * 2]);
        output.pump().unwrap();
        let s1 = page.read().unwrap();
        assert_eq!(s1.delay_frames, 7200 + frames as u32);

        // Dynamic update: 225.0 ms (2250 tenths of ms -> 10,800 frames).
        peer.push_delay_report(9, 2250);
        output.pump().unwrap();
        let s2 = page.read().unwrap();
        assert_eq!(s2.delay_frames, 10_800 + frames as u32);
        assert!(peer.0.lock().unwrap().sig_sent.contains(&vec![(9 << 4) | 2, 0x0D]));

        // Out-of-bounds report (1500.0 ms > 1000.0 ms) is rejected and does NOT move the page.
        peer.push_delay_report(10, MAX_DELAY_TENTHS_MS + 5000);
        output.pump().unwrap();
        let s3 = page.read().unwrap();
        assert_eq!(s3.delay_frames, 10_800 + frames as u32);
        assert!(peer
            .0
            .lock()
            .unwrap()
            .sig_sent
            .contains(&vec![(10 << 4) | 3, 0x0D, 0x18]));

        output.close().unwrap();
        let announce = fixture.join().unwrap().unwrap();
        assert_eq!(
            announce,
            ToDevice::Announce {
                persistent_id: 7,
                name: "Delay Sink".into(),
                kind: OutputKind::Headphones,
                rate: 48_000,
                channels: 2,
                hw_volume: false,
                initial_delay_frames: 7200 + frames as u32,
            }
        );
    }

    /// Verify A/V offset reporting against `lyra-v1.md` §8 (±2 ms bound) across
    /// an initial 150.0 ms AVDTP delay report and a live mid-stream shift to
    /// 250.0 ms, plus a positive control proving fixed-0 delay fails by >140 ms.
    #[test]
    fn av_offset_stays_within_lyra_section_8_bound_across_delay_report_changes() {
        let peer = MockChannels::new(Some(1500)); // 150.0 ms = 7200 frames at 48 kHz
        let stream = Stream::start(peer.clone()).unwrap();
        let rate = stream.rate();
        let frames = stream.pcm_frames();
        assert_eq!(rate, 48_000);

        let (_tmp, sock, ring, page, fixture) = spawn_device_fixture(65536);
        let mut output =
            Output::connect(&sock, 11, "AV Sync".into(), OutputKind::Headphones, stream, 0)
                .unwrap();

        // Write 32 packets of audio (426 ms at 640 frames/packet).
        let total_packets = 32usize;
        ring.write(&vec![0.0f32; frames * total_packets * 2]);

        // Phase 1: 150.0 ms reported delay (packets 0..16).
        let phase1_delay_frames = delay_tenths_ms_to_frames(1500, rate) as u64;
        let phase1_delay_ns = (phase1_delay_frames as i128 * 1_000_000_000 / i128::from(rate)) as i64;
        for i in 0..16 {
            output.pump().unwrap();
            if i == 15 {
                let now = monotonic_ns();
                let state = page.read().unwrap();
                // Packet 15 starts at frame 15 * frames and was transmitted at media_sent[15].0.
                let click_frame = (15 * frames) as u64;
                let tx_ns = peer.0.lock().unwrap().media_sent[15].0;
                let actual_heard_ns = tx_ns + phase1_delay_ns;
                let predicted_ns =
                    lyra_predicted_heard_ns(now, state, state.consumed, click_frame);
                let err_ms = (predicted_ns - actual_heard_ns) as f64 / 1e6;
                assert!(
                    err_ms.abs() < 2.0,
                    "phase 1 A/V offset {err_ms:.3} ms exceeds Lyra §8 ±2 ms bound"
                );
                // Positive control: without delay reporting, error would be ~150 ms.
                let fixed_zero = DeviceState {
                    delay_frames: frames as u32,
                    ..state
                };
                let wrong_pred =
                    lyra_predicted_heard_ns(now, fixed_zero, state.consumed, click_frame);
                let wrong_err_ms = (wrong_pred - actual_heard_ns).abs() as f64 / 1e6;
                assert!(
                    wrong_err_ms > 140.0,
                    "positive control expected >140 ms error without delay report, got {wrong_err_ms:.3} ms"
                );
            }
        }

        // Phase 2: live mid-stream delay report shift to 250.0 ms (packets 16..32).
        peer.push_delay_report(12, 2500);
        let phase2_delay_frames = delay_tenths_ms_to_frames(2500, rate) as u64;
        let phase2_delay_ns = (phase2_delay_frames as i128 * 1_000_000_000 / i128::from(rate)) as i64;
        for i in 16..total_packets {
            output.pump().unwrap();
            if i == total_packets - 1 {
                let now = monotonic_ns();
                let state = page.read().unwrap();
                let click_frame = (i * frames) as u64;
                let tx_ns = peer.0.lock().unwrap().media_sent[i].0;
                let actual_heard_ns = tx_ns + phase2_delay_ns;
                let predicted_ns =
                    lyra_predicted_heard_ns(now, state, state.consumed, click_frame);
                let err_ms = (predicted_ns - actual_heard_ns) as f64 / 1e6;
                assert!(
                    err_ms.abs() < 2.0,
                    "phase 2 A/V offset {err_ms:.3} ms exceeds Lyra §8 ±2 ms bound"
                );
            }
        }

        output.close().unwrap();
        fixture.join().unwrap().unwrap();
    }

    #[test]
    fn avrcp_play_pause_forwards_to_lyra_media_control_socket() {
        let peer = MockChannels::new(None);
        let stream = Stream::start(peer.clone()).unwrap();
        let (_tmp, dev_sock, _ring, _page, dev_fixture) = spawn_device_fixture(4096);

        // Local Choragus media-control server speaking real `ToMedia` / `FromMedia`.
        let media_tmp = tempfile::tempdir().unwrap();
        let media_path = media_tmp.path().join("media-control.sock");
        let media_listener = UnixListener::bind(&media_path).unwrap();
        let media_server = std::thread::spawn(move || -> io::Result<Vec<MediaAction>> {
            let (mut sock, _) = media_listener.accept()?;
            sock.set_read_timeout(Some(Duration::from_secs(5)))?;
            assert_eq!(
                wire::recv::<_, ToMedia>(&mut sock)?,
                ToMedia::Hello {
                    version: wire::VERSION,
                    lock_screen: true
                }
            );
            wire::send(&mut sock, &FromMedia::Welcome)?;
            let mut got = Vec::new();
            while let Ok(msg) = wire::recv::<_, ToMedia>(&mut sock) {
                if let ToMedia::Control { action, .. } = msg {
                    got.push(action);
                }
            }
            Ok(got)
        });

        let media = Media::connect(media_path.to_str().unwrap(), true).unwrap();
        let mut output = Output::connect(
            &dev_sock,
            9,
            "AVRCP Headset".into(),
            OutputKind::Headphones,
            stream,
            0,
        )
        .unwrap()
        .with_media(media);

        // PAUSE press + release, PLAY press + release, unsupported Volume Up press.
        peer.push_avctp(vec![0x10, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0x46, 0x00]);
        peer.push_avctp(vec![0x20, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0xC6, 0x00]);
        peer.push_avctp(vec![0x30, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0x44, 0x00]);
        peer.push_avctp(vec![0x40, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0xC4, 0x00]);
        peer.push_avctp(vec![0x50, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0x41, 0x00]);
        assert_eq!(output.poll_avctp().unwrap(), 2);

        // Verify the exact AVCTP responses returned to the headset.
        let sent = peer.0.lock().unwrap().avctp_sent.clone();
        assert_eq!(
            sent,
            vec![
                vec![0x12, 0x11, 0x0E, 0x09, 0x48, 0x7C, 0x46, 0x00],
                vec![0x22, 0x11, 0x0E, 0x09, 0x48, 0x7C, 0xC6, 0x00],
                vec![0x32, 0x11, 0x0E, 0x09, 0x48, 0x7C, 0x44, 0x00],
                vec![0x42, 0x11, 0x0E, 0x09, 0x48, 0x7C, 0xC4, 0x00],
                vec![0x52, 0x11, 0x0E, 0x08, 0x48, 0x7C, 0x41, 0x00],
            ]
        );

        // Malformed fragmented AVCTP PDU is rejected with InvalidData and dispatches nothing.
        peer.push_avctp(vec![0x64, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0x44, 0x00]);
        assert_eq!(
            output.poll_avctp().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        output.close().unwrap();
        dev_fixture.join().unwrap().unwrap();
        let actions = media_server.join().unwrap().unwrap();
        assert_eq!(actions, vec![MediaAction::Pause, MediaAction::Play]);
    }
}

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn delay_stereo_and_duration_bounds() {
        assert_eq!(initial_delay_frames(u32::MAX - 5, 100, usize::MAX), u32::MAX);
        assert_eq!(initial_delay_frames(128, 64, 512), 704);
        assert_eq!(checked_stereo_sample_len(usize::MAX), None);
        assert_eq!(checked_stereo_sample_len(1024), Some(2048));
        assert_eq!(checked_frame_duration_ns(48_000, 0), None);
        assert_eq!(checked_frame_duration_ns(48_000, 48_000), Some(1_000_000_000));
        assert_eq!(checked_frame_duration_ns(u64::MAX, 1), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_initial_delay_frames_monotonic_and_saturating() {
        let base: u32 = kani::any();
        let rep: u32 = kani::any();
        let pkt: usize = kani::any();
        let total = initial_delay_frames(base, rep, pkt);
        assert!(total >= base && total >= rep);
    }

    #[kani::proof]
    fn prove_checked_stereo_sample_len_exact_or_none() {
        let frames: usize = kani::any();
        match checked_stereo_sample_len(frames) {
            Some(samples) => {
                assert_eq!(samples / 2, frames);
                assert_eq!(samples % 2, 0);
            }
            None => {
                assert!(frames > usize::MAX / 2);
            }
        }
    }

    #[kani::proof]
    fn prove_checked_frame_duration_ns_zero_rate_and_overflow_safe() {
        let frames: u64 = kani::any();
        let rate: u32 = kani::any();
        kani::assume(frames <= 48_000 * 60 || frames == u64::MAX);
        kani::assume(rate == 0 || rate == 44_100 || rate == 48_000 || rate == 1);
        match checked_frame_duration_ns(frames, rate) {
            Some(ns) => {
                assert!(rate > 0);
                assert!(ns <= u64::MAX);
            }
            None => {
                assert!(rate == 0 || frames == u64::MAX);
            }
        }
    }
}
