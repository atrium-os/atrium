//! Bounded Aqueduct + postcard framing for `CLASS_INSTALLER = 22`.
//!
//! Hostile-peer discipline:
//! - Every payload length is checked against `MAX_FRAME_BYTES` before decoding.
//! - Zero `.unwrap()`, `.expect()`, unchecked slicing, or narrowing `as` casts
//!   on wire bytes.
//! - Trailing garbage after a postcard message is rejected.
//! - Every decoded request and response is structurally bounds-checked.

use std::io;

use aqueduct::{flag, Connection};
use serde::{de::DeserializeOwned, Serialize};

use crate::{
    ErrorCode, Event, HardwareReport, InstallPlan, InstallProgress, PartitionStrategy,
    PlanValidation, ProtoError, Request, Response, CLASS, MAX_AUDIO_DEVICES, MAX_DISKS, MAX_ERRORS,
    MAX_FRAME_BYTES, MAX_FREE_REGIONS_PER_DISK, MAX_GPUS, MAX_HID_DEVICES,
    MAX_LOG_LINES_PER_EVENT, MAX_LOG_LINE_LEN, MAX_NICS, MAX_PARTITIONS_PER_DISK, MAX_PCR_BANKS,
    MAX_PLANNED_PARTITIONS, MAX_STR_LEN, MAX_WARNINGS,
};

/// Result of reading one installer frame from an `aqueduct::Connection`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingFrame {
    Response(Response),
    Event(Event),
}

/// Serialize `value` into postcard bytes, enforcing `MAX_FRAME_BYTES`.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtoError> {
    let bytes = postcard::to_stdvec(value)
        .map_err(|e| ProtoError::new(ErrorCode::MalformedFrame, format!("encode error: {e}")))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::new(
            ErrorCode::FrameTooLarge,
            format!("frame {} exceeds {} bytes", bytes.len(), MAX_FRAME_BYTES),
        ));
    }
    Ok(bytes)
}

/// Deserialize `T` from bounded postcard bytes, rejecting oversize frames and
/// trailing unconsumed bytes.
pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtoError> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::new(
            ErrorCode::FrameTooLarge,
            format!("frame {} exceeds {} bytes", bytes.len(), MAX_FRAME_BYTES),
        ));
    }
    let (val, rest) = postcard::take_from_bytes::<T>(bytes)
        .map_err(|e| ProtoError::new(ErrorCode::MalformedFrame, format!("decode error: {e}")))?;
    if !rest.is_empty() {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            format!("unexpected {} trailing bytes in frame", rest.len()),
        ));
    }
    Ok(val)
}

fn check_str_bound(s: &str, max: usize, field: &str) -> Result<(), ProtoError> {
    if s.len() > max {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            format!("{field} length {} exceeds limit {max}", s.len()),
        ));
    }
    if s.bytes().any(|b| b == 0) {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            format!("{field} contains NUL byte"),
        ));
    }
    Ok(())
}

fn check_disk_identity_bounds(id: &crate::DiskIdentity) -> Result<(), ProtoError> {
    check_str_bound(&id.dev_node, 32, "dev_node")?;
    check_str_bound(&id.bus_path, MAX_STR_LEN, "bus_path")?;
    check_str_bound(&id.model, MAX_STR_LEN, "model")?;
    check_str_bound(&id.serial, MAX_STR_LEN, "serial")?;
    if let Some(wwn) = &id.wwn_or_eui64 {
        check_str_bound(wwn, 64, "wwn_or_eui64")?;
    }
    Ok(())
}

fn check_plan_bounds(plan: &InstallPlan) -> Result<(), ProtoError> {
    check_disk_identity_bounds(&plan.target_disk)?;
    check_str_bound(&plan.account.username, 64, "username")?;
    check_str_bound(&plan.account.full_name, MAX_STR_LEN, "full_name")?;
    check_str_bound(&plan.account.hostname, MAX_STR_LEN, "hostname")?;
    check_str_bound(&plan.account.timezone, 64, "timezone")?;
    check_str_bound(&plan.account.keymap, 64, "keymap")?;
    if let Some(wp) = &plan.account.work_persona {
        check_str_bound(&wp.name, 64, "work_persona.name")?;
        check_str_bound(&wp.color_token, 32, "work_persona.color_token")?;
    }
    if let Some(src) = &plan.payload_source {
        check_str_bound(src, MAX_STR_LEN, "payload_source")?;
    }
    match &plan.strategy {
        PartitionStrategy::GuidedErase { .. } => {}
        PartitionStrategy::DualBootAlongside {
            existing_esp_dev, ..
        } => {
            check_str_bound(existing_esp_dev, 64, "existing_esp_dev")?;
        }
        PartitionStrategy::Custom { partitions, .. } => {
            if partitions.len() > MAX_PLANNED_PARTITIONS {
                return Err(ProtoError::new(
                    ErrorCode::MalformedFrame,
                    format!(
                        "custom partition count {} exceeds limit {MAX_PLANNED_PARTITIONS}",
                        partitions.len()
                    ),
                ));
            }
            for p in partitions {
                if let Some(lbl) = &p.label {
                    check_str_bound(lbl, 64, "partition.label")?;
                }
                if let Some(dev) = &p.existing_dev {
                    check_str_bound(dev, 64, "partition.existing_dev")?;
                }
            }
        }
    }
    Ok(())
}

/// Enforce structural size limits on a decoded [`Request`].
pub fn validate_request_bounds(req: &Request) -> Result<(), ProtoError> {
    match req {
        Request::ProbeHardware
        | Request::ListDisks
        | Request::ExecuteInstall { .. }
        | Request::CancelInstall
        | Request::GetStatus
        | Request::Reboot { .. } => Ok(()),
        Request::ValidatePlan(plan) => check_plan_bounds(plan),
        Request::ArmInstall {
            confirmation_phrase,
            ..
        } => check_str_bound(confirmation_phrase, 128, "confirmation_phrase"),
    }
}

fn check_hardware_bounds(hw: &HardwareReport) -> Result<(), ProtoError> {
    check_str_bound(&hw.arch, 32, "arch")?;
    check_str_bound(&hw.cpu_model, MAX_STR_LEN, "cpu_model")?;
    check_str_bound(&hw.tpm.interface, 64, "tpm.interface")?;
    check_str_bound(&hw.tpm.manufacturer, 64, "tpm.manufacturer")?;
    check_str_bound(&hw.tpm.firmware_version, 64, "tpm.firmware_version")?;
    if hw.tpm.pcr_banks.len() > MAX_PCR_BANKS {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            "too many PCR banks",
        ));
    }
    if hw.gpus.len() > MAX_GPUS
        || hw.hid_devices.len() > MAX_HID_DEVICES
        || hw.nics.len() > MAX_NICS
        || hw.audio_devices.len() > MAX_AUDIO_DEVICES
    {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            "hardware inventory exceeds bounds",
        ));
    }
    Ok(())
}

fn check_plan_validation_bounds(pv: &PlanValidation) -> Result<(), ProtoError> {
    if pv.layout_preview.len() > MAX_PLANNED_PARTITIONS
        || pv.warnings.len() > MAX_WARNINGS
        || pv.errors.len() > MAX_ERRORS
        || pv.destructive_targets.len() > MAX_DISKS
    {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            "plan validation exceeds bounds",
        ));
    }
    Ok(())
}

fn check_progress_bounds(p: &InstallProgress) -> Result<(), ProtoError> {
    check_str_bound(&p.message, MAX_LOG_LINE_LEN, "progress.message")?;
    if p.log_lines.len() > MAX_LOG_LINES_PER_EVENT {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            "progress log line batch exceeds bounds",
        ));
    }
    for line in &p.log_lines {
        check_str_bound(line, MAX_LOG_LINE_LEN, "progress.log_line")?;
    }
    Ok(())
}

/// Enforce structural size limits on a decoded [`Response`].
pub fn validate_response_bounds(resp: &Response) -> Result<(), ProtoError> {
    match resp {
        Response::Hardware(hw) => check_hardware_bounds(hw),
        Response::Disks(list) => {
            if list.disks.len() > MAX_DISKS {
                return Err(ProtoError::new(
                    ErrorCode::MalformedFrame,
                    "disk list exceeds MAX_DISKS",
                ));
            }
            for d in &list.disks {
                check_disk_identity_bounds(&d.identity)?;
                if d.partitions.len() > MAX_PARTITIONS_PER_DISK
                    || d.free_regions.len() > MAX_FREE_REGIONS_PER_DISK
                {
                    return Err(ProtoError::new(
                        ErrorCode::MalformedFrame,
                        "disk partition list exceeds bounds",
                    ));
                }
            }
            Ok(())
        }
        Response::Plan(pv) => check_plan_validation_bounds(pv),
        Response::Armed(_) | Response::InstallStarted | Response::Cancel(_) | Response::Ack => {
            Ok(())
        }
        Response::Status(st) => {
            if st.recent_logs.len() > MAX_LOG_LINES_PER_EVENT * 4 {
                return Err(ProtoError::new(
                    ErrorCode::MalformedFrame,
                    "status recent_logs exceeds bounds",
                ));
            }
            Ok(())
        }
        Response::Error(err) => check_str_bound(&err.message, MAX_LOG_LINE_LEN, "error.message"),
    }
}

/// Send one typed [`Request`] over `aqueduct::Connection` on `CLASS_INSTALLER`.
pub fn send_request(conn: &mut Connection, req: &Request) -> io::Result<()> {
    validate_request_bounds(req).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let payload =
        encode_frame(req).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    conn.send_message(CLASS, req.opcode(), flag::RESPONSE_EXPECTED, &payload)
}

/// Receive one typed [`Request`] from `aqueduct::Connection`, rejecting wrong
/// class, oversize payloads, opcode mismatches, or malformed bytes.
pub fn recv_request(conn: &mut Connection) -> Result<Request, ProtoError> {
    let msg = conn
        .recv_message()
        .map_err(|e| ProtoError::new(ErrorCode::IoError, format!("recv error: {e}")))?;
    if msg.opcode_class != CLASS {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            format!("unexpected opcode class {}", msg.opcode_class),
        ));
    }
    if msg.payload.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::new(
            ErrorCode::FrameTooLarge,
            format!(
                "request payload {} exceeds {}",
                msg.payload.len(),
                MAX_FRAME_BYTES
            ),
        ));
    }
    let req: Request = decode_frame(&msg.payload)?;
    if msg.op != req.opcode() {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            format!("opcode header {} does not match payload {:?}", msg.op, req.opcode()),
        ));
    }
    validate_request_bounds(&req)?;
    Ok(req)
}

/// Send one typed [`Response`] for `request_op` over `aqueduct::Connection`.
pub fn send_response(
    conn: &mut Connection,
    request_op: u16,
    resp: &Response,
) -> io::Result<()> {
    validate_response_bounds(resp).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let payload =
        encode_frame(resp).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut flags = flag::IS_RESPONSE;
    if matches!(resp, Response::Error(_)) {
        flags |= flag::IS_ERROR;
    }
    conn.send_message(CLASS, request_op, flags, &payload)
}

/// Send one asynchronous [`Event`] over `aqueduct::Connection`.
pub fn send_event(conn: &mut Connection, ev: &Event) -> io::Result<()> {
    match ev {
        Event::Progress(p) => {
            check_progress_bounds(p)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
    }
    let payload =
        encode_frame(ev).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    conn.send_message(CLASS, crate::op::EVENT, flag::ASYNC_EVENT, &payload)
}

/// Receive either a [`Response`] or an [`Event`] from `conditord`.
pub fn recv_event_or_response(conn: &mut Connection) -> Result<IncomingFrame, ProtoError> {
    let msg = conn
        .recv_message()
        .map_err(|e| ProtoError::new(ErrorCode::IoError, format!("recv error: {e}")))?;
    if msg.opcode_class != CLASS {
        return Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            format!("unexpected opcode class {}", msg.opcode_class),
        ));
    }
    if msg.payload.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::new(
            ErrorCode::FrameTooLarge,
            format!(
                "incoming payload {} exceeds {}",
                msg.payload.len(),
                MAX_FRAME_BYTES
            ),
        ));
    }
    if (msg.flags & flag::ASYNC_EVENT) != 0 || msg.op == crate::op::EVENT {
        let ev: Event = decode_frame(&msg.payload)?;
        match &ev {
            Event::Progress(p) => check_progress_bounds(p)?,
        }
        return Ok(IncomingFrame::Event(ev));
    }
    let resp: Response = decode_frame(&msg.payload)?;
    validate_response_bounds(&resp)?;
    Ok(IncomingFrame::Response(resp))
}

/// Receive one [`Response`], rejecting unexpected async events.
pub fn recv_response(conn: &mut Connection) -> Result<Response, ProtoError> {
    match recv_event_or_response(conn)? {
        IncomingFrame::Response(resp) => Ok(resp),
        IncomingFrame::Event(_) => Err(ProtoError::new(
            ErrorCode::MalformedFrame,
            "unexpected async event when awaiting response",
        )),
    }
}
