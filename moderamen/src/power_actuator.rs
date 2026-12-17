//! Power actuation client bridging `moderamend` (`_moderamen`) to
//! `ostiarius` (privileged sleep/backlight/sysctl/lock) and `frescod`
//! (`SetDisplayBlank` / `QueryIdleMs`).

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::downstream::{FrescodReply, FrescodRequest};
use crate::power::PowerAction;
use crate::proto::{read_frame, write_frame};

pub const DEFAULT_OSTIARIUS_SOCKET: &str = "/atrium/sockets/ostiarius/ostiarius.sock";

const IO_TIMEOUT: Duration = Duration::from_millis(250);
const SUSPEND_IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OSTIARIUS_REPLY_BYTES: usize = 4096;

/// Sink executing [`PowerAction`] and user power commands against downstream actuators.
pub trait PowerActuatorSink: Send {
    fn execute(&mut self, action: &PowerAction) -> io::Result<()>;
    fn request_reboot(&mut self) -> io::Result<()>;
    fn request_shutdown(&mut self) -> io::Result<()>;
    fn query_idle_ms(&mut self) -> Option<(u64, bool)>;
}

/// No-op sink used by non-power tests (`run_server_on_listeners`).
pub struct NoopPowerActuator;

impl PowerActuatorSink for NoopPowerActuator {
    fn execute(&mut self, _action: &PowerAction) -> io::Result<()> {
        Ok(())
    }
    fn request_reboot(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn request_shutdown(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn query_idle_ms(&mut self) -> Option<(u64, bool)> {
        None
    }
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum OstiariusPowerReq {
    Lock,
    Suspend,
    Reboot,
    Shutdown,
    SetPowerPolicy { policy: u8 },
    SetEnergyCapMw { cap_mw: u64 },
    SetBacklight { percent: u8 },
    SetLockPersonasOnSleep {
        user: Option<String>,
        personas: Vec<String>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum OstiariusResp {
    Ok {
        #[allow(dead_code)]
        active: Option<String>,
    },
    Err {
        message: String,
    },
}

/// Real `ostiarius` + `frescod` power actuator client.
pub struct HostPowerActuator {
    ostiarius_sock: PathBuf,
    frescod_sock: PathBuf,
}

impl HostPowerActuator {
    pub fn new(ostiarius_sock: impl Into<PathBuf>, frescod_sock: impl Into<PathBuf>) -> Self {
        Self {
            ostiarius_sock: ostiarius_sock.into(),
            frescod_sock: frescod_sock.into(),
        }
    }

    fn call_ostiarius(&self, req: &OstiariusPowerReq) -> io::Result<()> {
        call_ostiarius_at(&self.ostiarius_sock, req)
    }

    fn call_frescod(&self, req: &FrescodRequest) -> io::Result<FrescodReply> {
        let mut s = UnixStream::connect(&self.frescod_sock)?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        write_frame(&mut s, req)?;
        read_frame::<FrescodReply, _>(&mut s)?.ok_or_else(|| {
            io::Error::new(ErrorKind::UnexpectedEof, "frescod closed connection")
        })
    }
}

fn call_ostiarius_at(sock: &Path, req: &OstiariusPowerReq) -> io::Result<()> {
    let mut s = UnixStream::connect(sock)?;
    let read_timeout = if matches!(req, OstiariusPowerReq::Suspend) {
        SUSPEND_IO_TIMEOUT
    } else {
        IO_TIMEOUT
    };
    let _ = s.set_read_timeout(Some(read_timeout));
    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
    let mut line = serde_json::to_vec(req)
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.to_string()))?;
    line.push(b'\n');
    s.write_all(&line)?;
    s.flush()?;

    let mut buf = Vec::with_capacity(128);
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "ostiarius closed connection",
                    ));
                }
                break;
            }
            Ok(_) => {
                if b[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_OSTIARIUS_REPLY_BYTES {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "ostiarius reply exceeds limit",
                    ));
                }
                buf.push(b[0]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let resp: OstiariusResp = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("ostiarius json: {e}")))?;
    match resp {
        OstiariusResp::Ok { .. } => Ok(()),
        OstiariusResp::Err { message } => {
            Err(io::Error::new(ErrorKind::PermissionDenied, message))
        }
    }
}

impl PowerActuatorSink for HostPowerActuator {
    fn execute(&mut self, action: &PowerAction) -> io::Result<()> {
        match action {
            PowerAction::SetPowerPolicy(policy) => {
                self.call_ostiarius(&OstiariusPowerReq::SetPowerPolicy { policy: *policy })
            }
            PowerAction::SetEnergyCapMw(cap_mw) => {
                self.call_ostiarius(&OstiariusPowerReq::SetEnergyCapMw { cap_mw: *cap_mw })
            }
            PowerAction::SetBacklight(percent) => {
                self.call_ostiarius(&OstiariusPowerReq::SetBacklight { percent: *percent })
            }
            PowerAction::LockSession => self.call_ostiarius(&OstiariusPowerReq::Lock),
            PowerAction::SuspendSystem => self.call_ostiarius(&OstiariusPowerReq::Suspend),
            PowerAction::SetLockPersonasOnSleep { owner, personas } => {
                self.call_ostiarius(&OstiariusPowerReq::SetLockPersonasOnSleep {
                    user: Some(owner.clone()),
                    personas: personas.clone(),
                })
            }
            PowerAction::SetDisplayBlank(blank) => {
                match self.call_frescod(&FrescodRequest::SetDisplayBlank { blank: *blank })? {
                    FrescodReply::DisplayBlankOk { .. } => Ok(()),
                    FrescodReply::Denied { reason } => {
                        Err(io::Error::new(ErrorKind::PermissionDenied, reason))
                    }
                    other => Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("unexpected frescod blank reply: {other:?}"),
                    )),
                }
            }
        }
    }

    fn request_reboot(&mut self) -> io::Result<()> {
        self.call_ostiarius(&OstiariusPowerReq::Reboot)
    }

    fn request_shutdown(&mut self) -> io::Result<()> {
        self.call_ostiarius(&OstiariusPowerReq::Shutdown)
    }

    fn query_idle_ms(&mut self) -> Option<(u64, bool)> {
        match self.call_frescod(&FrescodRequest::QueryIdleMs).ok()? {
            FrescodReply::IdleMs { idle_ms, blanked } => Some((idle_ms, blanked)),
            _ => None,
        }
    }
}
