//! A synchronous connection to the device-owning Frescod jail.
use atrium_gpu_app::{limits, ARCH_RDNA4, CODE_HEADER_SIZE, OP_RECORD};
use fresco_split::{
    chan::{self, Chan, Raw, Shm},
    gpu::GpuMsg,
};
use std::{io, os::fd::OwnedFd, os::unix::net::UnixStream, path::Path, time::Duration};

pub(super) struct Device {
    chan: Chan,
    upload: Shm,
    work: Shm,
}

fn err(e: io::Error) -> String {
    format!("F6: {e}")
}

fn receive(chan: &Chan) -> Result<(GpuMsg, Vec<OwnedFd>), String> {
    if let Raw::Rec(packet, fds) = chan.recv_raw().map_err(err)? {
        let msg = GpuMsg::decode(&packet).map_err(|e| format!("F6 invalid reply: {e:?}"))?;
        Ok((msg, fds))
    } else {
        Err("F6 closed or malformed reply".into())
    }
}

impl Device {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::connect(chan::connect(path).map_err(err)?)
    }

    pub(super) fn connect(chan: Chan) -> Result<Self, String> {
        // Socket options are shared by the duplicate descriptor.
        let socket = UnixStream::from(chan.try_clone().map_err(err)?.into_fd());
        socket
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(err)?;
        let (msg, fds) = receive(&chan)?;
        let GpuMsg::Hello {
            arch: ARCH_RDNA4,
            upload_bytes,
            work_bytes,
        } = msg
        else {
            return Err(format!("F6 expected RDNA4 Hello, got {msg:?}"));
        };
        let upload_bytes = usize::try_from(upload_bytes).map_err(|_| "F6 upload length")?;
        let work_bytes = usize::try_from(work_bytes).map_err(|_| "F6 work length")?;
        if upload_bytes != CODE_HEADER_SIZE + limits::MAX_CODE_BYTES as usize
            || work_bytes != limits::MAX_RECORDS * OP_RECORD
        {
            return Err("F6 invalid shared-memory size".into());
        }
        let [upload, work]: [OwnedFd; 2] = fds.try_into().map_err(|_| "F6 Hello fd count")?;
        Ok(Self {
            chan,
            upload: Shm::open(upload, upload_bytes).map_err(err)?,
            work: Shm::open(work, work_bytes).map_err(err)?,
        })
    }

    pub fn send(&self, msg: GpuMsg) -> Result<(), String> {
        self.chan.send_now_raw(&msg.encode(), &[]).map_err(err)
    }

    fn reply(&self, expected: GpuMsg) -> Result<(), String> {
        let (msg, fds) = receive(&self.chan)?;
        if msg == expected && fds.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "F6 expected {expected:?}, got {msg:?} with {} fds",
                fds.len()
            ))
        }
    }

    pub fn buffer(&self, id: u32, bytes: u32) -> Result<(u64, Shm), String> {
        self.send(GpuMsg::Buffer { id, bytes })?;
        let (msg, fds) = receive(&self.chan)?;
        match msg {
            GpuMsg::BufferOk {
                id: slot,
                va,
                bytes: size,
            } if slot == id
                && bytes == size
                && va != 0
                && va % 4 == 0
                && va.checked_add(u64::from(size)).is_some() =>
            {
                let [fd]: [OwnedFd; 1] = fds.try_into().map_err(|_| "F6 buffer fd count")?;
                Ok((va, Shm::open(fd, bytes as usize).map_err(err)?))
            }
            _ => Err(format!("F6 unexpected buffer reply {msg:?}")),
        }
    }

    pub fn write(&self, id: u32, offset: u32, bytes: u32) -> Result<(), String> {
        let Some(messages) = super::ordered_write(id, offset, bytes) else {
            return Ok(());
        };
        for msg in messages {
            self.send(msg)?;
        }
        self.reply(GpuMsg::ReadDone { id })
    }

    pub fn read(&self, id: u32, offset: u32, bytes: u32) -> Result<(), String> {
        self.send(GpuMsg::Read { id, offset, bytes })?;
        self.reply(GpuMsg::ReadDone { id })
    }

    pub fn load(&mut self, id: u32, code: &[u8]) -> Result<(), String> {
        self.upload
            .as_mut_slice()
            .get_mut(..code.len())
            .ok_or("F6 upload too large")?
            .copy_from_slice(code);
        self.send(GpuMsg::Code {
            id,
            bytes: u32::try_from(code.len()).map_err(|_| "F6 code length")?,
        })?;
        self.reply(GpuMsg::CodeOk { id })
    }

    pub fn graphics_resource(&self, message: GpuMsg, id: u32) -> Result<(), String> {
        self.send(message)?;
        self.reply(GpuMsg::GraphicsReady { id })
    }

    pub fn render(
        &mut self,
        fence: u32,
        draw: &fresco_split::gpu::GraphicsDraw,
    ) -> Result<(), String> {
        let bytes = draw.encode();
        self.work
            .as_mut_slice()
            .get_mut(..bytes.len())
            .ok_or("F6 graphics record too large")?
            .copy_from_slice(&bytes);
        self.send(GpuMsg::Render {
            fence,
            bytes: u32::try_from(bytes.len()).map_err(|_| "F6 graphics record length")?,
        })?;
        self.reply(GpuMsg::Done { fence })
    }

    pub fn submit(&mut self, fence: u32, records: &[u8]) -> Result<(), String> {
        self.work
            .as_mut_slice()
            .get_mut(..records.len())
            .ok_or("F6 work too large")?
            .copy_from_slice(records);
        self.send(GpuMsg::Submit {
            fence,
            bytes: u32::try_from(records.len()).map_err(|_| "F6 work length")?,
        })?;
        self.reply(GpuMsg::Done { fence })
    }
}
