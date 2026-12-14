//! The jailed A2DP/AVRCP driver. The control socket carries AVDTP signalling
//! and AVCTP control PDUs for one authorized link. The broker passes a dedicated
//! datagram fd when the media channel opens.

#![deny(clippy::undocumented_unsafe_blocks)]

use lyra_protocol::{client::Media, fdpass, peer, wire::OutputKind};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixDatagram, UnixStream},
    },
    time::Duration,
};
use vinculum_atrium_audio::Output;
use vinculum_audio::avrcp::{AvctpChannel, MAX_AVCTP_SDU};
use vinculum_audio::{Channels, Stream, MAX_SDU};
use vinculum_control::{
    audio::{FromHost, ToHost},
    encode, Reader, MAX_MESSAGE,
};

const MAX_PENDING: usize = 32;

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid audio channel reply")
}

struct Link {
    control: UnixStream,
    media: Option<UnixDatagram>,
    pending_signal: VecDeque<Vec<u8>>,
    pending_avctp: VecDeque<Vec<u8>>,
}

impl Link {
    fn new(control: UnixStream) -> Self {
        Self {
            control,
            media: None,
            pending_signal: VecDeque::new(),
            pending_avctp: VecDeque::new(),
        }
    }

    fn receive(&mut self) -> io::Result<FromHost> {
        // Read precisely one frame: the descriptor rides on the next byte.
        let mut header = [0; 4];
        self.control.read_exact(&mut header)?;
        let len = usize::try_from(u32::from_le_bytes(header)).map_err(|_| bad())?;
        if len > MAX_MESSAGE {
            return Err(bad());
        }
        let mut body = vec![0; len];
        self.control.read_exact(&mut body)?;
        let mut reader = Reader::default();
        reader.push(&header);
        reader.push(&body);
        reader.next().map_err(|_| bad())?.ok_or_else(bad)
    }

    fn control_readable(&self) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.control.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is a single initialized pollfd with a live socket.
        let r = unsafe { libc::poll(&mut fd, 1, 0) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(r > 0 && fd.revents != 0)
    }

    fn push_pending(queue: &mut VecDeque<Vec<u8>>, data: Vec<u8>) -> io::Result<()> {
        if queue.len() >= MAX_PENDING || data.len() > MAX_SDU {
            return Err(bad());
        }
        queue.push_back(data);
        Ok(())
    }

    fn send(&mut self, msg: ToHost) -> io::Result<()> {
        self.control.write_all(&encode(&msg))
    }
}

impl Channels for Link {
    fn send_signal(&mut self, packet: &[u8]) -> io::Result<()> {
        self.send(ToHost::Signal(packet.to_vec()))
    }

    fn recv_signal(&mut self, reply: &mut [u8; MAX_SDU]) -> io::Result<usize> {
        let bytes = if let Some(queued) = self.pending_signal.pop_front() {
            queued
        } else {
            let mut found = None;
            for _ in 0..=MAX_PENDING {
                match self.receive()? {
                    FromHost::Signal(b) => {
                        found = Some(b);
                        break;
                    }
                    FromHost::Avctp(b) => Self::push_pending(&mut self.pending_avctp, b)?,
                    _ => return Err(bad()),
                }
            }
            found.ok_or_else(bad)?
        };
        reply
            .get_mut(..bytes.len())
            .ok_or_else(bad)?
            .copy_from_slice(&bytes);
        Ok(bytes.len())
    }

    fn try_recv_signal(&mut self, buf: &mut [u8; MAX_SDU]) -> io::Result<Option<usize>> {
        if let Some(bytes) = self.pending_signal.pop_front() {
            buf.get_mut(..bytes.len())
                .ok_or_else(bad)?
                .copy_from_slice(&bytes);
            return Ok(Some(bytes.len()));
        }
        for _ in 0..MAX_PENDING {
            if !self.control_readable()? {
                return Ok(None);
            }
            match self.receive()? {
                FromHost::Signal(bytes) => {
                    buf.get_mut(..bytes.len())
                        .ok_or_else(bad)?
                        .copy_from_slice(&bytes);
                    return Ok(Some(bytes.len()));
                }
                FromHost::Avctp(bytes) => Self::push_pending(&mut self.pending_avctp, bytes)?,
                _ => return Err(bad()),
            }
        }
        Ok(None)
    }

    fn open_media(&mut self) -> io::Result<u16> {
        self.send(ToHost::OpenMedia)?;
        let mut mtu = None;
        for _ in 0..=MAX_PENDING {
            match self.receive()? {
                FromHost::MediaReady { mtu: m } => {
                    mtu = Some(m);
                    break;
                }
                FromHost::Signal(b) => Self::push_pending(&mut self.pending_signal, b)?,
                FromHost::Avctp(b) => Self::push_pending(&mut self.pending_avctp, b)?,
                _ => return Err(bad()),
            }
        }
        let mtu = mtu.ok_or_else(bad)?;
        let socket = UnixDatagram::from(fdpass::recv_fd(self.control.as_raw_fd())?);
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        self.media = Some(socket);
        Ok(mtu)
    }

    fn close_media(&mut self) -> io::Result<()> {
        self.send(ToHost::CloseMedia)?;
        let mut closed = false;
        for _ in 0..=MAX_PENDING {
            match self.receive()? {
                FromHost::MediaClosed => {
                    closed = true;
                    break;
                }
                FromHost::Signal(b) => Self::push_pending(&mut self.pending_signal, b)?,
                FromHost::Avctp(b) => Self::push_pending(&mut self.pending_avctp, b)?,
                _ => return Err(bad()),
            }
        }
        if !closed {
            return Err(bad());
        }
        self.media = None;
        Ok(())
    }

    fn send_media(&mut self, packet: &[u8]) -> io::Result<()> {
        let sent = self.media.as_ref().ok_or_else(bad)?.send(packet)?;
        if sent != packet.len() {
            return Err(bad());
        }
        Ok(())
    }
}

impl AvctpChannel for Link {
    fn try_recv_avctp(&mut self, buf: &mut [u8; MAX_AVCTP_SDU]) -> io::Result<Option<usize>> {
        if let Some(bytes) = self.pending_avctp.pop_front() {
            buf.get_mut(..bytes.len())
                .ok_or_else(bad)?
                .copy_from_slice(&bytes);
            return Ok(Some(bytes.len()));
        }
        for _ in 0..MAX_PENDING {
            if !self.control_readable()? {
                return Ok(None);
            }
            match self.receive()? {
                FromHost::Avctp(bytes) => {
                    buf.get_mut(..bytes.len())
                        .ok_or_else(bad)?
                        .copy_from_slice(&bytes);
                    return Ok(Some(bytes.len()));
                }
                FromHost::Signal(bytes) => Self::push_pending(&mut self.pending_signal, bytes)?,
                _ => return Err(bad()),
            }
        }
        Ok(None)
    }

    fn send_avctp(&mut self, packet: &[u8]) -> io::Result<()> {
        self.send(ToHost::Avctp(packet.to_vec()))
    }
}

fn run(host: &str, uid: u32, device: &str, media_socket: Option<&str>) -> io::Result<()> {
    let control = UnixStream::connect(host)?;
    if peer::peer_uid(control.as_raw_fd())? != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "wrong vinculumd uid",
        ));
    }
    let mut link = Link::new(control);
    let FromHost::Attach { id, name } = link.receive()? else {
        return Err(bad());
    };
    link.control
        .set_read_timeout(Some(Duration::from_secs(10)))?;
    link.control
        .set_write_timeout(Some(Duration::from_secs(1)))?;
    let stream = Stream::start(link)?;
    eprintln!(
        "vinculum-audio: authorized output {name:?}, {} Hz (delay_reporting={})",
        stream.rate(),
        stream.delay_reporting(),
    );
    let mut output = Output::connect(device, id, name, OutputKind::Headphones, stream, 0)?;
    if let Some(path) = media_socket {
        match Media::connect(path, true) {
            Ok(media) => output = output.with_media(media),
            Err(err) => eprintln!("vinculum-audio: media-control unavailable ({path}): {err}"),
        }
    }
    loop {
        output.pump()?;
        if let Err(err) = output.poll_avctp() {
            if err.kind() == io::ErrorKind::InvalidData {
                return Err(err);
            }
            eprintln!("vinculum-audio: media-control: {err}");
            output.set_media(None);
        }
    }
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let (host, uid, device, media) = match args.as_slice() {
        [_, host, uid, device] => (host.as_str(), uid.as_str(), device.as_str(), None),
        [_, host, uid, device, media] => (
            host.as_str(),
            uid.as_str(),
            device.as_str(),
            Some(media.as_str()),
        ),
        _ => {
            return Err(io::Error::other(
                "usage: vinculum-audio BLUETOOTH_SOCKET HOST_UID AUDIO_DEVICE_SOCKET [MEDIA_CONTROL_SOCKET]",
            ));
        }
    };
    let uid = uid
        .parse()
        .map_err(|_| io::Error::other("invalid host uid"))?;
    loop {
        if let Err(e) = run(host, uid, device, media) {
            eprintln!("vinculum-audio: {e}");
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_demultiplexes_interleaved_signal_and_avctp_frames() {
        let (mut host_end, client_end) = UnixStream::pair().unwrap();
        client_end
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut link = Link::new(client_end);

        // Host sends an AVCTP Play command ahead of an AVDTP DELAYREPORT.
        let avctp_pdu = vec![0x10, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0x44, 0x00];
        let delay_pdu = vec![0x20, 0x0D, 0x04, 0x05, 0xDC];
        host_end
            .write_all(&encode(&FromHost::Avctp(avctp_pdu.clone())))
            .unwrap();
        host_end
            .write_all(&encode(&FromHost::Signal(delay_pdu.clone())))
            .unwrap();

        let mut sig_buf = [0u8; MAX_SDU];
        let n = link.try_recv_signal(&mut sig_buf).unwrap().unwrap();
        assert_eq!(&sig_buf[..n], delay_pdu.as_slice());

        // The interleaved AVCTP frame was queued and is returned on poll.
        let mut avctp_buf = [0u8; MAX_AVCTP_SDU];
        let m = link.try_recv_avctp(&mut avctp_buf).unwrap().unwrap();
        assert_eq!(&avctp_buf[..m], avctp_pdu.as_slice());

        // Outgoing AVCTP reply reaches the host framed as ToHost::Avctp.
        let reply = vec![0x12, 0x11, 0x0E, 0x09, 0x48, 0x7C, 0x44, 0x00];
        link.send_avctp(&reply).unwrap();
        let mut raw = [0u8; 64];
        let r = host_end.read(&mut raw).unwrap();
        let mut reader = Reader::default();
        reader.push(&raw[..r]);
        assert_eq!(
            reader.next::<ToHost>().unwrap(),
            Some(ToHost::Avctp(reply))
        );
    }
}
