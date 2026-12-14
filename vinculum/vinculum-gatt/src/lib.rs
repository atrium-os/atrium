//! ATT/GATT client and HID-over-GATT discovery, sans-I/O (Core 6.0 Vol 3
//! Parts F and G; HOGP 1.0; BAS; DIS).
//!
//! [`Hogp`] runs on the fixed ATT channel (CID 4) of an encrypted LE link
//! with a bond: it exchanges the MTU, discovers the primary services, and
//! for the HID service (0x1812) reads the Report Map and each Report's
//! Report Reference, then enables notifications on the input reports. From
//! Device Information (0x180A) it reads the PnP ID, from Battery (0x180F)
//! the level, with notifications when offered. When everything is known it
//! emits [`Out::Ready`]; after that, notifications become [`Out::Report`]
//! and [`Out::Battery`].
//!
//! The peer is untrusted: every response is length-checked, the counts of
//! services, characteristics and descriptors are capped, the Report Map is
//! at most [`MAX_REPORT_MAP`] bytes, and a response to a request we did not
//! send is a protocol error. Requests the peer sends us (we have no GATT
//! database worth showing it) get an MTU answer or an Error Response. It
//! is fuzzed (`fuzz/fuzz_targets/hogp.rs`).
#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::VecDeque;

pub const ATT_CID: u16 = 0x0004;
/// Our ATT MTU (Exchange MTU).
pub const OUR_MTU: u16 = 247;
/// The default LE ATT MTU before an exchange.
pub const DEFAULT_MTU: u16 = 23;
/// HOGP 1.0 §2.6.1: a Report Map is at most 512 bytes.
pub const MAX_REPORT_MAP: usize = 512;
pub const MAX_SERVICES: usize = 32;
pub const MAX_CHARS: usize = 96;
pub const MAX_DESCS: usize = 192;
/// ATT transaction timeout (Vol 3 Part F §3.3.3): the link is then unusable
/// for ATT, and the caller drops it.
pub const ATT_TIMEOUT_MS: u64 = 30_000;

pub mod op {
    pub const ERROR_RSP: u8 = 0x01;
    pub const MTU_REQ: u8 = 0x02;
    pub const MTU_RSP: u8 = 0x03;
    pub const FIND_INFO_REQ: u8 = 0x04;
    pub const FIND_INFO_RSP: u8 = 0x05;
    pub const READ_BY_TYPE_REQ: u8 = 0x08;
    pub const READ_BY_TYPE_RSP: u8 = 0x09;
    pub const READ_REQ: u8 = 0x0A;
    pub const READ_RSP: u8 = 0x0B;
    pub const READ_BLOB_REQ: u8 = 0x0C;
    pub const READ_BLOB_RSP: u8 = 0x0D;
    pub const READ_BY_GROUP_REQ: u8 = 0x10;
    pub const READ_BY_GROUP_RSP: u8 = 0x11;
    pub const WRITE_REQ: u8 = 0x12;
    pub const WRITE_RSP: u8 = 0x13;
    pub const NOTIFY: u8 = 0x1B;
    pub const INDICATE: u8 = 0x1D;
    pub const CONFIRM: u8 = 0x1E;
    pub const WRITE_CMD: u8 = 0x52;
}

pub mod err {
    pub const INVALID_HANDLE: u8 = 0x01;
    pub const REQUEST_NOT_SUPPORTED: u8 = 0x06;
    pub const ATTRIBUTE_NOT_FOUND: u8 = 0x0A;
    pub const ATTRIBUTE_NOT_LONG: u8 = 0x0B;
}

pub mod uuid {
    pub const PRIMARY_SERVICE: u16 = 0x2800;
    pub const CHARACTERISTIC: u16 = 0x2803;
    pub const HID: u16 = 0x1812;
    pub const DEVICE_INFO: u16 = 0x180A;
    pub const BATTERY: u16 = 0x180F;
    pub const REPORT_MAP: u16 = 0x2A4B;
    pub const REPORT: u16 = 0x2A4D;
    pub const PNP_ID: u16 = 0x2A50;
    pub const BATTERY_LEVEL: u16 = 0x2A19;
    pub const REPORT_REFERENCE: u16 = 0x2908;
    pub const CCCD: u16 = 0x2902;
}

/// Characteristic properties.
pub mod prop {
    pub const READ: u8 = 0x02;
    pub const WRITE_NO_RSP: u8 = 0x04;
    pub const WRITE: u8 = 0x08;
    pub const NOTIFY: u8 = 0x10;
}

/// Report Reference types (HIDS 1.0 §3.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportType {
    Input,
    Output,
    Feature,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Device {
    pub report_map: Vec<u8>,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub battery: Option<u8>,
    /// Input reports: value handle → report id (0 when the map has none).
    pub inputs: Vec<(u16, u8)>,
    /// Output reports: report id → value handle.
    pub outputs: Vec<(u8, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// An ATT PDU to send on CID 4.
    Send(Vec<u8>),
    /// Discovery is done and notifications are on.
    Ready(Device),
    Report { id: u8, data: Vec<u8> },
    Battery(u8),
    /// Not a HID device, or it broke the protocol: stop using ATT on this
    /// link (the caller may disconnect).
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Service {
    start: u16,
    end: u16,
    uuid: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Char {
    decl: u16,
    props: u8,
    value: u16,
    uuid: u16,
    /// Last handle of its descriptors.
    end: u16,
    service: u16,
    cccd: Option<u16>,
    reference: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    ReportMap,
    Reference(usize),
    Pnp,
    Battery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Mtu,
    Services { from: u16 },
    Chars { svc: usize, from: u16 },
    Descs { ch: usize, from: u16 },
    Read { target: Target, handle: u16, offset: u16 },
    Write { handle: u16, value: Vec<u8> },
    /// No request: plan the next stage once the ones before are answered.
    Stage(Stage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Characteristics are in: discover the descriptors we need.
    Descriptors,
    /// Descriptors are in: read the Report Map, references, PnP, battery.
    Reads,
    /// References are in: enable input notifications.
    Notifications,
}

/// One HID-over-GATT session on one link.
pub struct Hogp {
    mtu: u16,
    queue: VecDeque<Op>,
    /// The request in flight, and when it was sent.
    pending: Option<(Op, u64)>,
    services: Vec<Service>,
    chars: Vec<Char>,
    descs: usize,
    dev: Device,
    /// Report references read, per characteristic index.
    refs: Vec<(usize, u8, ReportType)>,
    ready: bool,
    failed: bool,
    battery_handle: Option<u16>,
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

/// 16-bit form of a UUID given as 2 or 16 bytes (LE); None for a 128-bit
/// UUID off the Bluetooth base.
fn uuid16(b: &[u8]) -> Option<u16> {
    const BASE_LO: u64 = u64::from_le_bytes([0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80]);
    const BASE_HI: u32 = u32::from_le_bytes([0x00, 0x10, 0x00, 0x00]);
    match b.len() {
        2 => Some(u16le(b, 0)),
        16 if u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) == BASE_LO
            && u32::from_le_bytes([b[8], b[9], b[10], b[11]]) == BASE_HI
            && b[14] == 0
            && b[15] == 0 =>
        {
            Some(u16le(b, 12))
        }
        _ => None,
    }
}

impl Default for Hogp {
    fn default() -> Self {
        Self::new()
    }
}

impl Hogp {
    pub fn new() -> Hogp {
        Hogp {
            mtu: DEFAULT_MTU,
            queue: VecDeque::from([Op::Mtu, Op::Services { from: 1 }]),
            pending: None,
            services: Vec::new(),
            chars: Vec::new(),
            descs: 0,
            dev: Device::default(),
            refs: Vec::new(),
            ready: false,
            failed: false,
            battery_handle: None,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Sends the first request.
    pub fn start(&mut self, now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        self.pump(now_ms, &mut out);
        out
    }

    /// When the request in flight times out (then the caller drops the link).
    pub fn deadline(&self) -> Option<u64> {
        self.pending.as_ref().map(|(_, t)| t.saturating_add(ATT_TIMEOUT_MS))
    }

    /// An output report for the device: a Write Command on its Report
    /// value (HOGP: Output Reports take Write Without Response).
    pub fn output(&self, id: u8, data: &[u8]) -> Option<Vec<u8>> {
        let &(_, handle) = self.dev.outputs.iter().find(|(i, _)| *i == id)?;
        if data.len() + 3 > self.mtu as usize {
            return None;
        }
        let mut p = vec![op::WRITE_CMD];
        p.extend_from_slice(&handle.to_le_bytes());
        p.extend_from_slice(data);
        Some(p)
    }

    fn fail(&mut self, why: impl Into<String>, out: &mut Vec<Out>) {
        if !self.failed {
            self.failed = true;
            self.queue.clear();
            self.pending = None;
            out.push(Out::Failed(why.into()));
        }
    }

    fn pump(&mut self, now_ms: u64, out: &mut Vec<Out>) {
        if self.failed || self.pending.is_some() {
            return;
        }
        let o = loop {
            match self.queue.pop_front() {
                None => {
                    if !self.ready {
                        self.finish(out);
                    }
                    return;
                }
                Some(Op::Stage(st)) => {
                    let r = match st {
                        Stage::Descriptors => self.plan(),
                        Stage::Reads => self.plan_reads(),
                        Stage::Notifications => self.plan_notifications(),
                    };
                    if let Err(e) = r {
                        return self.fail(e, out);
                    }
                }
                Some(o) => break o,
            }
        };
        let pdu = match &o {
            Op::Mtu => {
                let mut p = vec![op::MTU_REQ];
                p.extend_from_slice(&OUR_MTU.to_le_bytes());
                p
            }
            Op::Services { from } => req_range(op::READ_BY_GROUP_REQ, *from, 0xFFFF, Some(uuid::PRIMARY_SERVICE)),
            Op::Chars { svc, from } => req_range(op::READ_BY_TYPE_REQ, *from, self.services[*svc].end, Some(uuid::CHARACTERISTIC)),
            Op::Descs { ch, from } => req_range(op::FIND_INFO_REQ, *from, self.chars[*ch].end, None),
            Op::Read { handle, offset: 0, .. } => {
                let mut p = vec![op::READ_REQ];
                p.extend_from_slice(&handle.to_le_bytes());
                p
            }
            Op::Read { handle, offset, .. } => {
                let mut p = vec![op::READ_BLOB_REQ];
                p.extend_from_slice(&handle.to_le_bytes());
                p.extend_from_slice(&offset.to_le_bytes());
                p
            }
            Op::Write { handle, value } => {
                let mut p = vec![op::WRITE_REQ];
                p.extend_from_slice(&handle.to_le_bytes());
                p.extend_from_slice(value);
                p
            }
            Op::Stage(_) => unreachable!("handled above"),
        };
        self.pending = Some((o, now_ms));
        out.push(Out::Send(pdu));
    }

    /// An ATT PDU from the peer.
    pub fn on_pdu(&mut self, pdu: &[u8], now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        let Some(&code) = pdu.first() else { return out };
        match code {
            op::NOTIFY | op::INDICATE => {
                if code == op::INDICATE {
                    out.push(Out::Send(vec![op::CONFIRM]));
                }
                if pdu.len() >= 3 {
                    self.notification(u16le(pdu, 1), &pdu[3..], &mut out);
                }
            }
            // Requests to our (empty) server.
            op::MTU_REQ if pdu.len() == 3 => {
                let mut p = vec![op::MTU_RSP];
                p.extend_from_slice(&OUR_MTU.to_le_bytes());
                out.push(Out::Send(p));
                // The MTU is the smaller of the two sides' (§3.4.2.2).
                self.mtu = u16le(pdu, 1).clamp(DEFAULT_MTU, OUR_MTU);
            }
            // Commands (bit 6) and signed writes get no response.
            c if c & 0x40 != 0 => {}
            c if is_request(c) => {
                let mut p = vec![op::ERROR_RSP, c];
                let handle = if pdu.len() >= 3 { u16le(pdu, 1) } else { 0 };
                p.extend_from_slice(&handle.to_le_bytes());
                let discovery = matches!(c, op::FIND_INFO_REQ | 0x06 | op::READ_BY_TYPE_REQ | op::READ_BY_GROUP_REQ);
                p.push(if discovery { err::ATTRIBUTE_NOT_FOUND } else if c == op::READ_REQ || c == op::READ_BLOB_REQ { err::INVALID_HANDLE } else { err::REQUEST_NOT_SUPPORTED });
                out.push(Out::Send(p));
            }
            _ => self.response(pdu, now_ms, &mut out),
        }
        out
    }

    fn notification(&mut self, handle: u16, value: &[u8], out: &mut Vec<Out>) {
        if !self.ready {
            // Before discovery is done we don't know what it is.
            return;
        }
        if let Some(&(_, id)) = self.dev.inputs.iter().find(|(h, _)| *h == handle) {
            out.push(Out::Report { id, data: value.to_vec() });
        } else if Some(handle) == self.battery_handle {
            if let Some(&pct) = value.first() {
                out.push(Out::Battery(pct.min(100)));
            }
        }
    }

    fn response(&mut self, pdu: &[u8], now_ms: u64, out: &mut Vec<Out>) {
        let Some((o, _)) = self.pending.take() else {
            return self.fail("ATT response with no request outstanding", out);
        };
        let code = pdu[0];
        let error = if code == op::ERROR_RSP {
            if pdu.len() != 5 {
                return self.fail("malformed ATT Error Response", out);
            }
            Some(pdu[4])
        } else {
            None
        };
        let ok = match o {
            Op::Mtu => self.on_mtu_rsp(pdu, code, error, out),
            Op::Services { from } => match self.on_services_rsp(from, pdu, code, error, out) {
                Some(done) => {
                    if done {
                        self.services_done();
                    }
                    true
                }
                None => false,
            },
            Op::Chars { svc, from } => self.on_chars_rsp(svc, from, pdu, code, error, out),
            Op::Descs { ch, from } => self.on_descs_rsp(ch, from, pdu, code, error, out),
            Op::Read { target, handle, offset } => self.on_read_rsp(target, handle, offset, pdu, code, error, out),
            Op::Stage(_) => unreachable!("never pending"),
            Op::Write { .. } => self.on_write_rsp(pdu, code, error, out),
        };
        if ok {
            self.pump(now_ms, out);
        }
    }

    fn on_mtu_rsp(&mut self, pdu: &[u8], code: u8, error: Option<u8>, out: &mut Vec<Out>) -> bool {
        match (code, error) {
            (op::MTU_RSP, _) if pdu.len() == 3 => {
                self.mtu = u16le(pdu, 1).clamp(DEFAULT_MTU, OUR_MTU);
                true
            }
            // A server that can't change it keeps the default.
            (_, Some(_)) => true,
            _ => {
                self.fail("bad Exchange MTU response", out);
                false
            }
        }
    }

    /// Returns `Some(true)` if service discovery finished, `Some(false)` if another
    /// `Op::Services` round was queued, or `None` on protocol failure.
    fn on_services_rsp(&mut self, from: u16, pdu: &[u8], code: u8, error: Option<u8>, out: &mut Vec<Out>) -> Option<bool> {
        match error {
            Some(err::ATTRIBUTE_NOT_FOUND) => Some(true),
            Some(e) => {
                self.fail(att_err_msg("service discovery: ATT error ", e), out);
                None
            }
            None => {
                if code != op::READ_BY_GROUP_RSP || pdu.len() < 2 {
                    self.fail("bad Read By Group Type response", out);
                    return None;
                }
                let len = pdu[1] as usize;
                let mut rest = &pdu[2..];
                let ok_len = match len {
                    6 => !rest.is_empty() && rest.len() % 6 == 0,
                    20 => !rest.is_empty() && rest.len() % 20 == 0,
                    _ => false,
                };
                if !ok_len {
                    self.fail("bad Read By Group Type response", out);
                    return None;
                }
                let mut last = from - 1;
                while !rest.is_empty() {
                    let (e, next) = rest.split_at(len);
                    rest = next;
                    let (start, end) = (u16le(e, 0), u16le(e, 2));
                    if start == 0 || end < start || start <= last {
                        self.fail("service handles out of order", out);
                        return None;
                    }
                    last = end;
                    if self.services.len() >= MAX_SERVICES {
                        self.fail("too many services", out);
                        return None;
                    }
                    if let Some(u) = uuid16(&e[4..]) {
                        self.services.push(Service { start, end, uuid: u });
                    }
                }
                if last == 0xFFFF {
                    Some(true)
                } else {
                    self.queue.push_front(Op::Services { from: last + 1 });
                    Some(false)
                }
            }
        }
    }

    fn on_chars_rsp(&mut self, svc: usize, from: u16, pdu: &[u8], code: u8, error: Option<u8>, out: &mut Vec<Out>) -> bool {
        match error {
            Some(err::ATTRIBUTE_NOT_FOUND) => true,
            Some(e) => {
                self.fail(att_err_msg("characteristic discovery: ATT error ", e), out);
                false
            }
            None => {
                if code != op::READ_BY_TYPE_RSP || pdu.len() < 2 {
                    self.fail("bad Read By Type response", out);
                    return false;
                }
                let len = pdu[1] as usize;
                let mut rest = &pdu[2..];
                let ok_len = match len {
                    7 => !rest.is_empty() && rest.len() % 7 == 0,
                    21 => !rest.is_empty() && rest.len() % 21 == 0,
                    _ => false,
                };
                if !ok_len {
                    self.fail("bad Read By Type response", out);
                    return false;
                }
                let s = self.services[svc];
                let mut last = from - 1;
                while !rest.is_empty() {
                    let (e, next) = rest.split_at(len);
                    rest = next;
                    let decl = u16le(e, 0);
                    let (props, value) = (e[2], u16le(e, 3));
                    let min_decl = self.chars.last().filter(|c| c.service == s.start).map_or(0, |c| c.value);
                    if decl <= last || decl <= min_decl || decl < s.start || decl > s.end || value <= decl || value > s.end {
                        self.fail("characteristic handles out of range", out);
                        return false;
                    }
                    last = decl;
                    if self.chars.len() >= MAX_CHARS {
                        self.fail("too many characteristics", out);
                        return false;
                    }
                    // A characteristic's descriptors run to the next
                    // declaration (fixed up below) or the service end.
                    if let Some(prev) = self.chars.last_mut().filter(|c| c.service == s.start) {
                        prev.end = decl - 1;
                    }
                    let u = uuid16(&e[5..]).unwrap_or(0);
                    self.chars.push(Char { decl, props, value, uuid: u, end: s.end, service: s.start, cccd: None, reference: None });
                }
                if last < s.end {
                    self.queue.push_front(Op::Chars { svc, from: last + 1 });
                }
                true
            }
        }
    }

    fn on_descs_rsp(&mut self, ch: usize, from: u16, pdu: &[u8], code: u8, error: Option<u8>, out: &mut Vec<Out>) -> bool {
        match error {
            Some(err::ATTRIBUTE_NOT_FOUND) => true,
            Some(e) => {
                self.fail(att_err_msg("descriptor discovery: ATT error ", e), out);
                false
            }
            None => {
                if code != op::FIND_INFO_RSP || pdu.len() < 2 {
                    self.fail("bad Find Information response", out);
                    return false;
                }
                let mut rest = &pdu[2..];
                let (len, ok_len) = match pdu[1] {
                    1 => (4, !rest.is_empty() && rest.len() % 4 == 0),
                    2 => (18, !rest.is_empty() && rest.len() % 18 == 0),
                    _ => {
                        self.fail("bad Find Information format", out);
                        return false;
                    }
                };
                if !ok_len {
                    self.fail("bad Find Information response", out);
                    return false;
                }
                let c = self.chars[ch];
                let mut last = from - 1;
                while !rest.is_empty() {
                    let (e, next) = rest.split_at(len);
                    rest = next;
                    let h = u16le(e, 0);
                    if h <= last || h > c.end {
                        self.fail("descriptor handles out of range", out);
                        return false;
                    }
                    last = h;
                    self.descs += 1;
                    if self.descs > MAX_DESCS {
                        self.fail("too many descriptors", out);
                        return false;
                    }
                    match uuid16(&e[2..]) {
                        Some(uuid::CCCD) => self.chars[ch].cccd = Some(h),
                        Some(uuid::REPORT_REFERENCE) => self.chars[ch].reference = Some(h),
                        _ => {}
                    }
                }
                if last < c.end {
                    self.queue.push_front(Op::Descs { ch, from: last + 1 });
                }
                true
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_read_rsp(
        &mut self,
        target: Target,
        handle: u16,
        offset: u16,
        pdu: &[u8],
        code: u8,
        error: Option<u8>,
        out: &mut Vec<Out>,
    ) -> bool {
        let value = match (code, error) {
            (op::READ_RSP, _) if offset == 0 => &pdu[1..],
            (op::READ_BLOB_RSP, _) if offset > 0 => &pdu[1..],
            // The end of a long value read exactly at a boundary.
            (_, Some(err::ATTRIBUTE_NOT_LONG | err::INVALID_HANDLE)) if offset > 0 => &[][..],
            (_, Some(e)) => {
                let mut msg = String::from("read ");
                push_hex(&mut msg, handle);
                msg.push_str(": ATT error ");
                push_hex(&mut msg, e as u16);
                self.fail(msg, out);
                return false;
            }
            _ => {
                self.fail("bad read response", out);
                return false;
            }
        };
        let full = value.len() == self.mtu as usize - 1;
        if self.read_value(target, value, out).is_err() {
            return false;
        }
        // A full response means there may be more (Read Blob).
        if full && target == Target::ReportMap {
            let next = offset as usize + value.len();
            if next >= MAX_REPORT_MAP {
                self.fail("Report Map over 512 bytes", out);
                return false;
            }
            self.queue.push_front(Op::Read { target, handle, offset: next as u16 });
        }
        true
    }

    fn on_write_rsp(&mut self, pdu: &[u8], code: u8, error: Option<u8>, out: &mut Vec<Out>) -> bool {
        match (code, error) {
            (op::WRITE_RSP, _) if pdu.len() == 1 => true,
            (_, Some(e)) => {
                self.fail(att_err_msg("enabling notifications: ATT error ", e), out);
                false
            }
            _ => {
                self.fail("bad Write response", out);
                false
            }
        }
    }

    fn services_done(&mut self) {
        // Characteristics of the services we use, in order.
        let mut ops: Vec<Op> = Vec::with_capacity(self.services.len() + 1);
        for (i, s) in self.services.iter().enumerate() {
            if matches!(s.uuid, uuid::HID | uuid::DEVICE_INFO | uuid::BATTERY) {
                ops.push(Op::Chars { svc: i, from: s.start });
            }
        }
        ops.push(Op::Stage(Stage::Descriptors));
        for o in ops.into_iter().rev() {
            self.queue.push_front(o);
        }
    }

    /// Plans descriptor discovery and reads for what the services hold.
    fn plan(&mut self) -> Result<(), String> {
        if !self.services.iter().any(|s| s.uuid == uuid::HID) {
            return Err("no HID service".into());
        }
        let mut ops = Vec::with_capacity(self.chars.len() + 1);
        for (i, c) in self.chars.iter().enumerate() {
            let svc = self.services.iter().find(|s| s.start == c.service).map(|s| s.uuid);
            let wanted = matches!((svc, c.uuid), (Some(uuid::HID), uuid::REPORT) | (Some(uuid::BATTERY), uuid::BATTERY_LEVEL));
            if wanted && c.end > c.value {
                ops.push(Op::Descs { ch: i, from: c.value + 1 });
            }
        }
        ops.push(Op::Stage(Stage::Reads));
        for o in ops.into_iter().rev() {
            self.queue.push_front(o);
        }
        Ok(())
    }

    /// After descriptors: the reads, then the notification writes.
    fn plan_reads(&mut self) -> Result<(), String> {
        let hid = |c: &Char, svcs: &[Service], u| svcs.iter().any(|s| s.start == c.service && s.uuid == u);
        let map = self.chars.iter().find(|c| c.uuid == uuid::REPORT_MAP && hid(c, &self.services, uuid::HID)).ok_or("no Report Map")?;
        let mut ops = Vec::with_capacity(self.chars.len() + 2);
        ops.push(Op::Read { target: Target::ReportMap, handle: map.value, offset: 0 });
        for (i, c) in self.chars.iter().enumerate() {
            if c.uuid == uuid::REPORT && hid(c, &self.services, uuid::HID) {
                if let Some(r) = c.reference {
                    ops.push(Op::Read { target: Target::Reference(i), handle: r, offset: 0 });
                }
            }
            if c.uuid == uuid::PNP_ID && hid(c, &self.services, uuid::DEVICE_INFO) && c.props & prop::READ != 0 {
                ops.push(Op::Read { target: Target::Pnp, handle: c.value, offset: 0 });
            }
            if c.uuid == uuid::BATTERY_LEVEL && hid(c, &self.services, uuid::BATTERY) && c.props & prop::READ != 0 {
                ops.push(Op::Read { target: Target::Battery, handle: c.value, offset: 0 });
                if c.props & prop::NOTIFY != 0 {
                    if let Some(cccd) = c.cccd {
                        self.battery_handle = Some(c.value);
                        ops.push(Op::Write { handle: cccd, value: vec![1, 0] });
                    }
                }
            }
        }
        ops.push(Op::Stage(Stage::Notifications));
        for o in ops.into_iter().rev() {
            self.queue.push_front(o);
        }
        Ok(())
    }

    /// After the reads: which reports are which; enable input notifications.
    fn plan_notifications(&mut self) -> Result<(), String> {
        let mut ops = Vec::with_capacity(self.chars.len() + 1);
        for &(i, id, ty) in &self.refs {
            let c = self.chars[i];
            match ty {
                ReportType::Input => {
                    if c.props & prop::NOTIFY == 0 {
                        continue;
                    }
                    let cccd = c.cccd.ok_or("input report without a CCCD")?;
                    self.dev.inputs.push((c.value, id));
                    ops.push(Op::Write { handle: cccd, value: vec![1, 0] });
                }
                ReportType::Output => self.dev.outputs.push((id, c.value)),
                ReportType::Feature => {}
            }
        }
        if self.dev.inputs.is_empty() {
            return Err("no input reports".into());
        }
        for o in ops.into_iter().rev() {
            self.queue.push_front(o);
        }
        Ok(())
    }

    fn read_value(&mut self, target: Target, v: &[u8], out: &mut Vec<Out>) -> Result<(), ()> {
        match target {
            Target::ReportMap => {
                if self.dev.report_map.len() + v.len() > MAX_REPORT_MAP {
                    self.fail("Report Map over 512 bytes", out);
                    return Err(());
                }
                self.dev.report_map.extend_from_slice(v);
            }
            Target::Reference(i) => {
                if v.len() != 2 {
                    self.fail("bad Report Reference", out);
                    return Err(());
                }
                let ty = match v[1] {
                    1 => ReportType::Input,
                    2 => ReportType::Output,
                    3 => ReportType::Feature,
                    _ => {
                        self.fail("bad Report Reference type", out);
                        return Err(());
                    }
                };
                self.refs.push((i, v[0], ty));
            }
            Target::Pnp => {
                if v.len() == 7 {
                    self.dev.vendor = u16le(v, 1);
                    self.dev.product = u16le(v, 3);
                    self.dev.version = u16le(v, 5);
                }
            }
            Target::Battery => self.dev.battery = v.first().map(|p| (*p).min(100)),
        }
        Ok(())
    }

    /// Every stage is done.
    fn finish(&mut self, out: &mut Vec<Out>) {
        self.ready = true;
        out.push(Out::Ready(self.dev.clone()));
    }
}

fn push_hex(s: &mut String, v: u16) {
    s.push_str("0x");
    let mut started = false;
    let mut emit = |shift: u32| {
        let d = ((v >> shift) & 0xF) as u8;
        if d != 0 || started || shift == 0 {
            started = true;
            s.push((if d < 10 { b'0' + d } else { b'a' + (d - 10) }) as char);
        }
    };
    emit(12);
    emit(8);
    emit(4);
    emit(0);
}

fn att_err_msg(prefix: &str, e: u8) -> String {
    let mut s = String::with_capacity(prefix.len() + 4);
    s.push_str(prefix);
    push_hex(&mut s, e as u16);
    s
}

fn is_request(c: u8) -> bool {
    matches!(c, 0x02 | 0x04 | 0x06 | 0x08 | 0x0A | 0x0C | 0x0E | 0x10 | 0x12 | 0x16 | 0x18 | 0x20)
}

fn req_range(code: u8, start: u16, end: u16, ty: Option<u16>) -> Vec<u8> {
    let mut p = vec![code];
    p.extend_from_slice(&start.to_le_bytes());
    p.extend_from_slice(&end.to_le_bytes());
    if let Some(t) = ty {
        p.extend_from_slice(&t.to_le_bytes());
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_continuation_rejects_backward_handles() {
        let mut c = Hogp::new();
        let _ = c.start(0);
        // Complete MTU exchange -> sends Read By Group Type from 1.
        let _ = c.on_pdu(&[op::MTU_RSP, 23, 0], 0);
        // First response: a non-BT 128-bit UUID service 1..=9 -> queues Services { from: 10 }.
        let mut rsp1 = vec![op::READ_BY_GROUP_RSP, 20];
        rsp1.extend_from_slice(&1u16.to_le_bytes());
        rsp1.extend_from_slice(&9u16.to_le_bytes());
        rsp1.extend_from_slice(&[0xAA; 16]);
        let out1 = c.on_pdu(&rsp1, 0);
        assert!(matches!(out1.as_slice(), [Out::Send(p)] if p[0] == op::READ_BY_GROUP_REQ && u16le(p, 1) == 10));
        // Second response repeats 1..=9 (< from=10): must fail instead of looping.
        let out2 = c.on_pdu(&rsp1, 0);
        assert!(matches!(out2.as_slice(), [Out::Failed(_)]), "{out2:?}");
    }

    #[test]
    fn chars_rejects_decl_overlapping_prev_value() {
        let mut c = Hogp::new();
        let _ = c.start(0);
        let _ = c.on_pdu(&[op::MTU_RSP, 64, 0], 0);
        // HID service 1..=20 (all handles covered -> moves directly to chars).
        let mut svc_rsp = vec![op::READ_BY_GROUP_RSP, 6];
        svc_rsp.extend_from_slice(&1u16.to_le_bytes());
        svc_rsp.extend_from_slice(&0xFFFFu16.to_le_bytes());
        svc_rsp.extend_from_slice(&uuid::HID.to_le_bytes());
        let out1 = c.on_pdu(&svc_rsp, 0);
        assert!(matches!(out1.as_slice(), [Out::Send(p)] if p[0] == op::READ_BY_TYPE_REQ));
        // Characteristic 1 has decl=2, value=10; Characteristic 2 has decl=5 (<= 10), value=6.
        let mut ch_rsp = vec![op::READ_BY_TYPE_RSP, 7];
        ch_rsp.extend_from_slice(&2u16.to_le_bytes());
        ch_rsp.push(prop::READ);
        ch_rsp.extend_from_slice(&10u16.to_le_bytes());
        ch_rsp.extend_from_slice(&uuid::REPORT_MAP.to_le_bytes());
        ch_rsp.extend_from_slice(&5u16.to_le_bytes());
        ch_rsp.push(prop::READ);
        ch_rsp.extend_from_slice(&6u16.to_le_bytes());
        ch_rsp.extend_from_slice(&uuid::REPORT.to_le_bytes());
        let out2 = c.on_pdu(&ch_rsp, 0);
        assert!(matches!(out2.as_slice(), [Out::Failed(_)]), "{out2:?}");
    }

    #[test]
    fn descs_continuation_rejects_backward_handles() {
        let mut c = Hogp::new();
        let _ = c.start(0);
        let _ = c.on_pdu(&[op::MTU_RSP, 64, 0], 0);
        let mut svc_rsp = vec![op::READ_BY_GROUP_RSP, 6];
        svc_rsp.extend_from_slice(&1u16.to_le_bytes());
        svc_rsp.extend_from_slice(&0xFFFFu16.to_le_bytes());
        svc_rsp.extend_from_slice(&uuid::HID.to_le_bytes());
        let _ = c.on_pdu(&svc_rsp, 0);
        // Single Report char decl=2, value=3, end=0xFFFF -> requests Descs { ch: 0, from: 4 }.
        let mut ch_rsp = vec![op::READ_BY_TYPE_RSP, 7];
        ch_rsp.extend_from_slice(&2u16.to_le_bytes());
        ch_rsp.push(prop::READ | prop::NOTIFY);
        ch_rsp.extend_from_slice(&3u16.to_le_bytes());
        ch_rsp.extend_from_slice(&uuid::REPORT.to_le_bytes());
        let out_ch = c.on_pdu(&ch_rsp, 0);
        assert!(matches!(out_ch.as_slice(), [Out::Send(p)] if p[0] == op::READ_BY_TYPE_REQ));
        // End char discovery with ATTRIBUTE_NOT_FOUND -> starts Find Info from 4.
        let out_nf = c.on_pdu(&[op::ERROR_RSP, op::READ_BY_TYPE_REQ, 3, 0, err::ATTRIBUTE_NOT_FOUND], 0);
        assert!(matches!(out_nf.as_slice(), [Out::Send(p)] if p[0] == op::FIND_INFO_REQ && u16le(p, 1) == 4));
        // First Find Info response: handle 4 -> next Find Info from 5.
        let mut d_rsp = vec![op::FIND_INFO_RSP, 1];
        d_rsp.extend_from_slice(&4u16.to_le_bytes());
        d_rsp.extend_from_slice(&uuid::CCCD.to_le_bytes());
        let out_d1 = c.on_pdu(&d_rsp, 0);
        assert!(matches!(out_d1.as_slice(), [Out::Send(p)] if p[0] == op::FIND_INFO_REQ && u16le(p, 1) == 5));
        // Second Find Info repeats handle 4 (< from=5): must fail.
        let out_d2 = c.on_pdu(&d_rsp, 0);
        assert!(matches!(out_d2.as_slice(), [Out::Failed(_)]), "{out_d2:?}");
    }

    #[test]
    fn deadline_saturates_at_u64_max() {
        let mut c = Hogp::new();
        let _ = c.start(u64::MAX - 10);
        assert_eq!(c.deadline(), Some(u64::MAX));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn parse_err(pdu: &[u8]) -> Result<Option<u8>, ()> {
        if pdu[0] == op::ERROR_RSP {
            if pdu.len() != 5 {
                return Err(());
            }
            Ok(Some(pdu[4]))
        } else {
            Ok(None)
        }
    }

    fn empty_hogp() -> Hogp {
        Hogp {
            mtu: DEFAULT_MTU,
            queue: VecDeque::with_capacity(4),
            pending: None,
            services: Vec::with_capacity(4),
            chars: Vec::with_capacity(4),
            descs: 0,
            dev: Device::default(),
            refs: Vec::with_capacity(2),
            ready: false,
            failed: false,
            battery_handle: None,
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_att_pdu_decoding_and_mtu_bounds_no_panic() {
        let mut c = empty_hogp();
        let now_ms: u64 = kani::any();
        // Exercise requests, notifications/indications, commands, and stray responses.
        let pdu: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= pdu.len());

        let _ = c.on_pdu(&pdu[..len], now_ms);
        assert!(c.mtu >= DEFAULT_MTU && c.mtu <= OUR_MTU);
        assert_eq!(c.deadline(), None);

        // Exercise Exchange MTU response clamping in [DEFAULT_MTU, OUR_MTU].
        let mtu_pdu: [u8; 5] = kani::any();
        let mtu_len: usize = kani::any();
        kani::assume((1..=mtu_pdu.len()).contains(&mtu_len));
        let mut out = Vec::with_capacity(2);
        if let Ok(error) = parse_err(&mtu_pdu[..mtu_len]) {
            c.on_mtu_rsp(&mtu_pdu[..mtu_len], mtu_pdu[0], error, &mut out);
        }
        assert!(c.mtu >= DEFAULT_MTU && c.mtu <= OUR_MTU);

        c.dev.outputs.push((1, 10));
        let data: [u8; 6] = kani::any();
        let dlen: usize = kani::any();
        kani::assume(dlen <= data.len());
        if let Some(pkt) = c.output(1, &data[..dlen]) {
            assert!(pkt.len() <= c.mtu as usize);
        }
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn prove_service_discovery_handle_range_invariants() {
        let mut c = empty_hogp();
        let from: u16 = kani::any();
        kani::assume(from >= 1);
        if from > 1 {
            c.services.push(Service { start: 1, end: from - 1, uuid: uuid::HID });
        }

        // Covers error rsp and len=6 with 1 entry (8 bytes) or truncated headers.
        let pdu: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume((1..=pdu.len()).contains(&len));

        let mut out = Vec::with_capacity(2);
        if let Ok(error) = parse_err(&pdu[..len]) {
            c.on_services_rsp(from, &pdu[..len], pdu[0], error, &mut out);
        }

        assert!(c.services.len() <= MAX_SERVICES);
        if let Some(s0) = c.services.first() {
            assert!(s0.start > 0 && s0.start <= s0.end);
        }
        if let Some(s1) = c.services.get(1) {
            assert!(s1.start > 0 && s1.start <= s1.end);
            assert!(c.services[0].end < s1.start);
        }
        if let Some(Op::Services { from: next_from }) = c.queue.front() {
            assert!(*next_from > from);
        }
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn prove_char_discovery_handle_range_invariants() {
        let mut c = empty_hogp();
        let s_start: u16 = kani::any();
        let s_end: u16 = kani::any();
        kani::assume(s_start >= 1 && s_start <= s_end);
        c.services.push(Service { start: s_start, end: s_end, uuid: uuid::HID });

        let has_prev: bool = kani::any();
        let from: u16 = kani::any();
        if has_prev {
            let p_decl: u16 = kani::any();
            let p_val: u16 = kani::any();
            kani::assume(p_decl >= s_start && p_val > p_decl && p_val < s_end);
            kani::assume(from > p_val && from <= s_end);
            c.chars.push(Char {
                decl: p_decl,
                props: prop::READ,
                value: p_val,
                uuid: uuid::REPORT_MAP,
                end: s_end,
                service: s_start,
                cccd: None,
                reference: None,
            });
        } else {
            kani::assume(from >= s_start && from <= s_end);
        }

        // Covers error rsp and len=7 with 1 entry (9 bytes).
        let pdu: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume((1..=pdu.len()).contains(&len));

        let mut out = Vec::with_capacity(2);
        if let Ok(error) = parse_err(&pdu[..len]) {
            c.on_chars_rsp(0, from, &pdu[..len], pdu[0], error, &mut out);
        }

        assert!(c.chars.len() <= MAX_CHARS);
        if let Some(ch0) = c.chars.first() {
            assert!(ch0.decl > 0 && ch0.decl < ch0.value && ch0.value <= ch0.end);
            assert!(s_start <= ch0.decl && ch0.end <= s_end);
        }
        if let Some(ch1) = c.chars.get(1) {
            assert!(ch1.decl > 0 && ch1.decl < ch1.value && ch1.value <= ch1.end);
            assert!(s_start <= ch1.decl && ch1.end <= s_end);
            assert!(c.chars[0].end < ch1.decl);
            assert!(c.chars[0].value <= c.chars[0].end);
        }
        if let Some(Op::Chars { svc: 0, from: next_from }) = c.queue.front() {
            assert!(*next_from > from && *next_from <= s_end);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_desc_discovery_handle_range_invariants() {
        let mut c = empty_hogp();
        let c_decl: u16 = kani::any();
        let c_val: u16 = kani::any();
        let c_end: u16 = kani::any();
        kani::assume(c_decl >= 1 && c_val > c_decl && c_end > c_val);
        c.services.push(Service { start: c_decl, end: c_end, uuid: uuid::HID });
        c.chars.push(Char {
            decl: c_decl,
            props: prop::READ | prop::NOTIFY,
            value: c_val,
            uuid: uuid::REPORT,
            end: c_end,
            service: c_decl,
            cccd: None,
            reference: None,
        });

        let from: u16 = kani::any();
        kani::assume(from > c_val && from <= c_end);

        // Covers error rsp and fmt=1 (len=4) with up to 2 entries (10 bytes).
        let pdu: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume((1..=pdu.len()).contains(&len));

        let mut out = Vec::with_capacity(2);
        if let Ok(error) = parse_err(&pdu[..len]) {
            c.on_descs_rsp(0, from, &pdu[..len], pdu[0], error, &mut out);
        }

        assert!(c.descs <= MAX_DESCS);
        if let Some(h) = c.chars[0].cccd {
            assert!(h >= from && h <= c_end && h > c_val);
        }
        if let Some(h) = c.chars[0].reference {
            assert!(h >= from && h <= c_end && h > c_val);
        }
        if let Some(Op::Descs { ch: 0, from: next_from }) = c.queue.front() {
            assert!(*next_from > from && *next_from <= c_end);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_read_offset_and_report_map_bounds() {
        let mut c = empty_hogp();
        let mtu: u16 = kani::any();
        c.mtu = mtu.clamp(DEFAULT_MTU, OUR_MTU);
        c.chars.push(Char {
            decl: 2,
            props: prop::READ,
            value: 3,
            uuid: uuid::REPORT,
            end: 4,
            service: 1,
            cccd: None,
            reference: Some(4),
        });

        let target = match kani::any::<u8>() % 4 {
            0 => Target::ReportMap,
            1 => Target::Reference(0),
            2 => Target::Pnp,
            _ => Target::Battery,
        };
        let near_cap: bool = kani::any();
        let offset: u16 = if target == Target::ReportMap {
            let off = if near_cap { (MAX_REPORT_MAP - 3) as u16 } else { 0 };
            c.dev.report_map = vec![0u8; off as usize];
            off
        } else {
            0
        };

        let pdu: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume((1..=pdu.len()).contains(&len));

        let mut out = Vec::with_capacity(2);
        if let Ok(error) = parse_err(&pdu[..len]) {
            c.on_read_rsp(target, 3, offset, &pdu[..len], pdu[0], error, &mut out);
        }

        assert!(c.dev.report_map.len() <= MAX_REPORT_MAP);
        if let Some(b) = c.dev.battery {
            assert!(b <= 100);
        }
        if let Some(Op::Read { target: Target::ReportMap, offset: next_off, .. }) = c.queue.front() {
            assert!(*next_off > offset && (*next_off as usize) < MAX_REPORT_MAP);
        }
    }
}
