//! TPM 2.0 transports: `/dev/tpm0` (FreeBSD `tpm(4)`) and `swtpm` sockets.

use std::ffi::CString;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Result, TpmError};
use crate::wire::{HEADER_SIZE, MAX_COMMAND_SIZE, MAX_RESPONSE_SIZE};

const SWTPM_TIMEOUT: Duration = Duration::from_secs(10);

/// Transport kind reported by `probe`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    DevTpm,
    SwtpmUnix,
    SwtpmTcp,
}

/// Raw TPM 2.0 command/response transport.
pub trait TpmTransport {
    /// Send one complete TPM 2.0 command frame and return the raw response frame.
    fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>>;

    /// Transport kind for diagnostics/probe.
    fn kind(&self) -> TransportKind;
}

/// FreeBSD `/dev/tpm0` character device transport.
pub struct DevTpm {
    fd: libc::c_int,
    path: PathBuf,
}

impl DevTpm {
    /// Open `/dev/tpm0` (or another TPM device node) read-write with `O_CLOEXEC`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_ref = path.as_ref();
        let path_str = path_ref
            .to_str()
            .ok_or(TpmError::InvalidArg("device path is not valid UTF-8"))?;
        let c_path = CString::new(path_str)
            .map_err(|_| TpmError::InvalidArg("device path contains NUL byte"))?;

        // SAFETY: `c_path` is a valid NUL-terminated CString; `open` takes two
        // arguments when `O_CREAT` is not set.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(TpmError::Io(std::io::Error::last_os_error()));
        }
        Ok(Self {
            fd,
            path: path_ref.to_path_buf(),
        })
    }

    /// Open the default FreeBSD TPM device `/dev/tpm0`.
    pub fn open_default() -> Result<Self> {
        Self::open("/dev/tpm0")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DevTpm {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` was opened by `libc::open` in `DevTpm::open`
            // and has not been closed yet.
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

impl TpmTransport for DevTpm {
    fn kind(&self) -> TransportKind {
        TransportKind::DevTpm
    }

    fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>> {
        if command.len() < HEADER_SIZE || command.len() > MAX_COMMAND_SIZE {
            return Err(TpmError::Framing("invalid TPM command size for /dev/tpm0"));
        }

        loop {
            // SAFETY: `self.fd` is an open file descriptor and `command` points
            // to `command.len()` valid readable bytes.
            let written = unsafe {
                libc::write(
                    self.fd,
                    command.as_ptr().cast::<libc::c_void>(),
                    command.len(),
                )
            };
            if written < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(TpmError::Io(err));
            }
            if usize::try_from(written).ok() != Some(command.len()) {
                return Err(TpmError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "short write to /dev/tpm0",
                )));
            }
            break;
        }

        let mut buf = [0u8; MAX_RESPONSE_SIZE];
        loop {
            // SAFETY: `self.fd` is an open file descriptor and `buf` provides
            // `MAX_RESPONSE_SIZE` writable bytes.
            let nread = unsafe {
                libc::read(
                    self.fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if nread < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(TpmError::Io(err));
            }
            let n = usize::try_from(nread)
                .map_err(|_| TpmError::Framing("negative read count from /dev/tpm0"))?;
            if n < HEADER_SIZE || n > MAX_RESPONSE_SIZE {
                return Err(TpmError::Framing("invalid response size from /dev/tpm0"));
            }
            return Ok(buf
                .get(..n)
                .ok_or(TpmError::Framing("response slice out of bounds"))?
                .to_vec());
        }
    }
}

/// Parsed `swtpm` endpoint specification (`unix:/path`, `/path`, `tcp:host:port`, `host:port`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwtpmSpec {
    Unix(PathBuf),
    Tcp(String),
}

impl SwtpmSpec {
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(TpmError::InvalidArg("empty swtpm spec"));
        }
        if let Some(path) = trimmed.strip_prefix("unix:") {
            if path.is_empty() {
                return Err(TpmError::InvalidArg("empty unix: swtpm path"));
            }
            return Ok(SwtpmSpec::Unix(PathBuf::from(path)));
        }
        if let Some(addr) = trimmed.strip_prefix("tcp:") {
            if addr.is_empty() || !addr.contains(':') {
                return Err(TpmError::InvalidArg("invalid tcp: swtpm address"));
            }
            return Ok(SwtpmSpec::Tcp(addr.to_string()));
        }
        if trimmed.starts_with('/') || trimmed.starts_with("./") || trimmed.starts_with("../") {
            return Ok(SwtpmSpec::Unix(PathBuf::from(trimmed)));
        }
        if trimmed.contains(':') {
            return Ok(SwtpmSpec::Tcp(trimmed.to_string()));
        }
        Ok(SwtpmSpec::Unix(PathBuf::from(trimmed)))
    }
}

enum SwtpmStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for SwtpmStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            SwtpmStream::Unix(s) => s.read(buf),
            SwtpmStream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for SwtpmStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            SwtpmStream::Unix(s) => s.write(buf),
            SwtpmStream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            SwtpmStream::Unix(s) => s.flush(),
            SwtpmStream::Tcp(s) => s.flush(),
        }
    }
}

/// Raw TPM 2.0 socket transport talking to `swtpm socket --tpm2`.
pub struct SwtpmTransport {
    stream: SwtpmStream,
    kind: TransportKind,
}

impl SwtpmTransport {
    /// Connect to a `swtpm` data socket using a [`SwtpmSpec`].
    pub fn connect(spec: &SwtpmSpec) -> Result<Self> {
        match spec {
            SwtpmSpec::Unix(path) => Self::connect_unix(path),
            SwtpmSpec::Tcp(addr) => Self::connect_tcp(addr),
        }
    }

    /// Connect to a `swtpm` UnixIO data socket.
    pub fn connect_unix(path: impl AsRef<Path>) -> Result<Self> {
        let s = UnixStream::connect(path.as_ref())?;
        s.set_read_timeout(Some(SWTPM_TIMEOUT))?;
        s.set_write_timeout(Some(SWTPM_TIMEOUT))?;
        Ok(Self {
            stream: SwtpmStream::Unix(s),
            kind: TransportKind::SwtpmUnix,
        })
    }

    /// Connect to a `swtpm` TCP data socket (`host:port`).
    pub fn connect_tcp(addr: &str) -> Result<Self> {
        let s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(SWTPM_TIMEOUT))?;
        s.set_write_timeout(Some(SWTPM_TIMEOUT))?;
        Ok(Self {
            stream: SwtpmStream::Tcp(s),
            kind: TransportKind::SwtpmTcp,
        })
    }
}

impl TpmTransport for SwtpmTransport {
    fn kind(&self) -> TransportKind {
        self.kind
    }

    fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>> {
        if command.len() < HEADER_SIZE || command.len() > MAX_COMMAND_SIZE {
            return Err(TpmError::Framing("invalid TPM command size for swtpm"));
        }

        self.stream.write_all(command)?;
        self.stream.flush()?;

        let mut hdr = [0u8; HEADER_SIZE];
        self.stream.read_exact(&mut hdr)?;

        let size_bytes: [u8; 4] = hdr
            .get(2..6)
            .ok_or(TpmError::Framing("header missing size"))?
            .try_into()
            .map_err(|_| TpmError::Framing("header size field invalid"))?;
        let declared_size = usize::try_from(u32::from_be_bytes(size_bytes))
            .map_err(|_| TpmError::BoundedLimit("swtpm response size overflows usize"))?;

        if declared_size < HEADER_SIZE {
            return Err(TpmError::Framing("swtpm response shorter than header"));
        }
        if declared_size > MAX_RESPONSE_SIZE {
            return Err(TpmError::BoundedLimit(
                "swtpm response exceeds MAX_RESPONSE_SIZE",
            ));
        }

        let mut frame = Vec::with_capacity(declared_size);
        frame.extend_from_slice(&hdr);
        let rest_len = declared_size - HEADER_SIZE;
        if rest_len > 0 {
            let mut rest = vec![0u8; rest_len];
            self.stream.read_exact(&mut rest)?;
            frame.extend_from_slice(&rest);
        }
        Ok(frame)
    }
}
