//! Reports to canonical events (docs/spec/atrium-input.md §5): keys and
//! buttons as presses and releases by HID usage, relative motion,
//! absolute position, wheels. One [`Decoder`] per device; it keeps what
//! is held so each report turns into the changes since the last.

use crate::hid::{self, Class, Descriptor, Usage};

/// What one report says, before the pointer stage and key repeat.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A key (keyboard page 0x07, consumer page 0x0C, system control).
    Key { usage: Usage, down: bool },
    /// A pointer button (page 0x09).
    Button { usage: Usage, down: bool },
    /// Relative motion in device counts.
    Motion { dx: i32, dy: i32 },
    /// Absolute position, 0..=1 across the device's range.
    Absolute { x: f32, y: f32 },
    /// Wheel detents (HID sign: positive is away from the user / right).
    Scroll { axis: Axis, detents: i32 },
    /// One touchpad frame: every contact the pad reported (lifted ones
    /// with `tip` false) and whether its button is down.
    Touch { contacts: Vec<Contact>, button: bool },
    /// A gamepad or joystick button, by the usage the descriptor gives it
    /// (page 0x09, or a one-bit control such as a D-pad direction).
    PadButton { usage: Usage, down: bool },
    /// A gamepad or joystick axis changed (spec §5.4): `value` is the
    /// logical range scaled to -32768..=32767. The hat switch
    /// ([`HAT`]) is 0..=7 clockwise from up, or -1 when centred.
    PadAxis { usage: Usage, value: i16 },
}

/// The hat switch (Generic Desktop 0x39): a gamepad's D-pad.
pub const HAT: Usage = hid::usage(hid::PAGE_DESKTOP, 0x39);
const PAGE_SIMULATION: u16 = 0x02;

/// What a gamepad's controls are: its buttons and axes by usage, in
/// descriptor order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PadLayout {
    pub buttons: Vec<Usage>,
    pub axes: Vec<Usage>,
}

/// How a gamepad field's value is read.
#[derive(Clone, Copy, PartialEq)]
enum PadControl {
    Button,
    Axis,
    Hat,
    Ignored,
}

fn pad_control(f: &hid::Field, u: Usage) -> PadControl {
    let page = (u >> 16) as u16;
    if f.relative || u & 0xffff == 0 {
        return PadControl::Ignored;
    }
    if u == HAT {
        return PadControl::Hat;
    }
    // Buttons, and the D-pad as four one-bit Generic Desktop controls
    // (0x90..=0x93: up, down, right, left).
    if page == hid::PAGE_BUTTON || (page == hid::PAGE_DESKTOP && (0x90..=0x93).contains(&(u & 0xffff))) {
        return PadControl::Button;
    }
    if (page == hid::PAGE_DESKTOP || page == PAGE_SIMULATION) && f.logical_max > f.logical_min {
        return PadControl::Axis;
    }
    PadControl::Ignored
}

/// `v` in `lo..=hi` scaled to `i16`, ends to ends.
fn scale_axis(v: i64, lo: i32, hi: i32) -> i16 {
    let (lo, hi) = (i64::from(lo), i64::from(hi));
    let t = (v.clamp(lo, hi) - lo) * 65535 / (hi - lo);
    (t - 32768) as i16
}

/// A hat switch's position, 0..=7 clockwise from up (a 4-way hat's
/// positions are doubled), or -1 for a value outside its range (centred).
fn hat_position(v: i64, lo: i32, hi: i32) -> i16 {
    let (lo, hi) = (i64::from(lo), i64::from(hi));
    if v < lo || v > hi {
        return -1;
    }
    let n = hi - lo + 1;
    if n == 4 {
        return ((v - lo) * 2) as i16;
    }
    if n != 8 {
        return -1;
    }
    (v - lo) as i16
}

/// One finger on a touchpad, in millimetres from the pad's corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Contact {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    /// Touching (else this report says the finger lifted).
    pub tip: bool,
    /// The pad thinks it is a finger, not a palm (Confidence usage;
    /// true when the pad does not say).
    pub confident: bool,
}

const FINGER: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x22);
const IN_RANGE: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x32);
const TIP: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x42);
const BARREL: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x44);
const CONFIDENCE: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x47);
const CONTACT_ID: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x51);
const CONTACT_COUNT: Usage = hid::usage(hid::PAGE_DIGITIZER, 0x54);
const BTN_PRIMARY: Usage = hid::usage(hid::PAGE_BUTTON, 1);
const BTN_SECONDARY: Usage = hid::usage(hid::PAGE_BUTTON, 2);

/// Upper bound on contacts buffered for a single touchscreen frame.
const MAX_TOUCH_CONTACTS: usize = 64;

/// Normalises an absolute axis value `v` across `logical_min..=logical_max`
/// into `0.0..=1.0`, returning `None` when the logical range is degenerate
/// (`logical_max <= logical_min`).
fn normalize_abs(v: i64, logical_min: i32, logical_max: i32) -> Option<f32> {
    let lo = i64::from(logical_min);
    let hi = i64::from(logical_max);
    let span = hi.checked_sub(lo)?;
    if span <= 0 {
        return None;
    }
    let clamped = v.clamp(lo, hi);
    let norm = ((clamped - lo) as f64 / span as f64) as f32;
    norm.is_finite().then(|| norm.clamp(0.0, 1.0))
}

/// One contact decoded from a touchscreen (`Class::Touch`) report.
#[derive(Debug, Clone, Copy, Default)]
struct ScreenContact {
    id: Option<u32>,
    x: Option<f32>,
    y: Option<f32>,
    tip: bool,
    has_tip: bool,
    in_range: Option<bool>,
    barrel: bool,
    confident: bool,
}

/// Touchscreen state per application collection: assembles hybrid-mode
/// frames when `Contact Count` spans reports and tracks the active primary
/// contact id so multi-touch drags stay on one finger.
#[derive(Debug, Default)]
struct TouchScreen {
    expect: usize,
    pending: Vec<ScreenContact>,
    primary_id: Option<u32>,
}

/// A touchpad frame being put together: hybrid-mode pads send a frame's
/// contacts over several reports, the count in the first.
#[derive(Debug, Default)]
struct Pending {
    expect: usize,
    contacts: Vec<Contact>,
    button: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Axis {
    Vertical,
    Horizontal,
}

pub struct Decoder {
    desc: Descriptor,
    /// Per application collection, what was held after the last report.
    held: Vec<Vec<Usage>>,
    /// Last absolute position per collection, to send only changes.
    abs: Vec<Option<(f32, f32)>>,
    /// Per collection, a touchpad frame in progress.
    touch: Vec<Pending>,
    /// Per collection, touchscreen frame assembly and primary contact tracking.
    screen: Vec<TouchScreen>,
    /// Per collection, each gamepad axis's last value.
    pad: Vec<Vec<(Usage, i16)>>,
}

/// Classes whose reports this decoder turns into events (pens come later,
/// spec §8).
fn decoded(c: Class) -> bool {
    matches!(
        c,
        Class::Pointer
            | Class::Keyboard
            | Class::SystemKeys
            | Class::MediaKeys
            | Class::Touch
            | Class::Touchpad
            | Class::Gamepad
            | Class::Joystick
    )
}

fn is_pad(c: Class) -> bool {
    matches!(c, Class::Gamepad | Class::Joystick)
}

/// Keyboard usages 1..=3 are ErrorRollOver, POSTFail, ErrorUndefined:
/// the keyboard cannot say what is held, so keep the last state.
fn phantom(u: Usage) -> bool {
    u >> 16 == u32::from(hid::PAGE_KEYBOARD) && (1..=3).contains(&(u & 0xffff))
}

impl Decoder {
    pub fn new(desc: Descriptor) -> Decoder {
        let n = desc.apps.len();
        Decoder {
            desc,
            held: vec![Vec::new(); n],
            abs: vec![None; n],
            touch: (0..n).map(|_| Pending::default()).collect(),
            screen: (0..n).map(|_| TouchScreen::default()).collect(),
            pad: vec![Vec::new(); n],
        }
    }

    pub fn descriptor(&self) -> &Descriptor {
        &self.desc
    }

    /// The report ids this device sends input on (0 if unnumbered).
    pub fn decodes_anything(&self) -> bool {
        self.desc.apps.iter().any(|a| decoded(a.class))
    }

    /// Turn one report (as read from hidraw: the id byte first on a
    /// numbered device) into events, appended to `out`.
    pub fn report(&mut self, report: &[u8], out: &mut Vec<Input>) {
        let (id, body) = if self.desc.numbered {
            match report.split_first() {
                Some((id, body)) => (*id, body),
                None => return,
            }
        } else {
            (0, report)
        };
        for app in 0..self.desc.apps.len() {
            if !decoded(self.desc.apps[app].class) {
                continue;
            }
            if self.desc.apps[app].class == Class::Touch {
                self.touchscreen(app, id, body, out);
                continue;
            }
            if self.desc.apps[app].class == Class::Touchpad {
                self.touchpad(app, id, body, out);
                continue;
            }
            if is_pad(self.desc.apps[app].class) {
                self.gamepad(app, id, body, out);
                continue;
            }
            let fields: Vec<&hid::Field> =
                self.desc.fields.iter().filter(|f| f.app == app && f.report_id == id).collect();
            if fields.is_empty() {
                continue;
            }
            let mut pressed: Vec<Usage> = Vec::new();
            let (mut dx, mut dy) = (0i32, 0i32);
            let (mut ax, mut ay) = (None, None);
            let mut phantom_state = false;
            let mut short = false;
            for f in fields {
                for k in 0..f.count {
                    let Some(v) = f.value(body, k) else {
                        short = true;
                        break;
                    };
                    if f.array {
                        if let Some(u) = f.usage_of_index(v) {
                            phantom_state |= phantom(u);
                            if !pressed.contains(&u) {
                                pressed.push(u);
                            }
                        }
                        continue;
                    }
                    let Some(u) = f.usage_at(k) else { continue };
                    if f.relative {
                        let v = v.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
                        match u {
                            hid::X => dx = dx.saturating_add(v),
                            hid::Y => dy = dy.saturating_add(v),
                            hid::WHEEL if v != 0 => out.push(Input::Scroll { axis: Axis::Vertical, detents: v }),
                            hid::AC_PAN if v != 0 => out.push(Input::Scroll { axis: Axis::Horizontal, detents: v }),
                            _ => {}
                        }
                    } else if u == hid::X || u == hid::Y {
                        if let Some(t) = normalize_abs(v, f.logical_min, f.logical_max) {
                            if u == hid::X { ax = Some(t) } else { ay = Some(t) }
                        }
                    } else if v != 0 && u & 0xffff != 0 && !pressed.contains(&u) {
                        // A one-bit (or on/off) control: buttons, modifiers,
                        // bitmap keyboards, media-key bits.
                        pressed.push(u);
                    }
                }
            }
            if short && pressed.is_empty() {
                // A truncated report says nothing about what is held.
                continue;
            }
            if dx != 0 || dy != 0 {
                out.push(Input::Motion { dx, dy });
            }
            if let (Some(x), Some(y)) = (ax, ay) {
                if self.abs[app] != Some((x, y)) {
                    self.abs[app] = Some((x, y));
                    out.push(Input::Absolute { x, y });
                }
            }
            if phantom_state {
                continue;
            }
            let held = &mut self.held[app];
            let event = |usage: Usage, down: bool| {
                if usage >> 16 == u32::from(hid::PAGE_BUTTON) {
                    Input::Button { usage, down }
                } else {
                    Input::Key { usage, down }
                }
            };
            for &u in held.iter().filter(|u| !pressed.contains(u)) {
                out.push(event(u, false));
            }
            for &u in pressed.iter().filter(|u| !held.contains(u)) {
                out.push(event(u, true));
            }
            *held = pressed;
        }
    }

    /// The pad's size in millimetres (its X and Y ranges), for a touchpad.
    pub fn pad_mm(&self) -> Option<(f32, f32)> {
        let f = |u| {
            self.desc
                .fields
                .iter()
                .find(|f| self.desc.apps[f.app].class == Class::Touchpad && f.collection_usage == FINGER && f.usage_at(0) == Some(u))
                .map(|f| (i64::from(f.logical_max) - i64::from(f.logical_min)) as f32 * f.mm_per_unit().unwrap_or(0.1))
        };
        Some((f(hid::X)?, f(hid::Y)?))
    }

    /// Decodes a `Class::Touch` (digitizer / touchscreen, usage `0x000d_0004`)
    /// report into absolute pointer motion (`Input::Absolute`) and pointer
    /// button presses/releases (`Input::Button`).
    ///
    /// Tracks the primary active contact across single-touch, parallel
    /// multi-touch, hybrid multi-report, and serial multi-touch descriptors.
    /// Truncated reports or degenerate axis ranges are ignored without
    /// mutating held state.
    fn touchscreen(&mut self, app: usize, id: u8, body: &[u8], out: &mut Vec<Input>) {
        let fields: Vec<&hid::Field> = self
            .desc
            .fields
            .iter()
            .filter(|f| f.app == app && f.report_id == id)
            .collect();
        if fields.is_empty() {
            return;
        }
        let has_finger_colls = fields.iter().any(|f| f.collection_usage == FINGER);
        let mut slots: Vec<(u32, ScreenContact)> = Vec::new();
        let mut count: Option<usize> = None;
        let mut report_barrel = false;

        for f in fields {
            for k in 0..f.count {
                let Some(v) = f.value(body, k) else {
                    // Truncated report: discard completely so held state stays intact.
                    return;
                };
                let Some(u) = (if f.array { f.usage_of_index(v) } else { f.usage_at(k) }) else {
                    continue;
                };
                if u == CONTACT_COUNT && (!has_finger_colls || f.collection_usage != FINGER) {
                    let clamped = usize::try_from(v.max(0))
                        .unwrap_or(MAX_TOUCH_CONTACTS)
                        .min(MAX_TOUCH_CONTACTS);
                    count = Some(clamped);
                    continue;
                }
                if has_finger_colls && f.collection_usage != FINGER {
                    if u == BARREL {
                        report_barrel |= v != 0;
                    }
                    continue;
                }
                if !matches!(u, TIP | IN_RANGE | BARREL | CONFIDENCE | CONTACT_ID | hid::X | hid::Y) {
                    continue;
                }
                let slot_key = if has_finger_colls { f.collection } else { 0 };
                let idx = if let Some(pos) = slots.iter().position(|(coll, _)| *coll == slot_key) {
                    pos
                } else {
                    if slots.len() >= MAX_TOUCH_CONTACTS {
                        continue;
                    }
                    slots.push((
                        slot_key,
                        ScreenContact {
                            confident: true,
                            ..ScreenContact::default()
                        },
                    ));
                    slots.len() - 1
                };
                let Some((_, c)) = slots.get_mut(idx) else {
                    continue;
                };
                match u {
                    TIP => {
                        c.tip = v != 0;
                        c.has_tip = true;
                    }
                    IN_RANGE => c.in_range = Some(v != 0),
                    BARREL => c.barrel = v != 0,
                    CONFIDENCE => c.confident = v != 0,
                    CONTACT_ID => c.id = Some(v as u32),
                    hid::X if !f.relative => c.x = normalize_abs(v, f.logical_min, f.logical_max),
                    hid::Y if !f.relative => c.y = normalize_abs(v, f.logical_min, f.logical_max),
                    _ => {}
                }
            }
        }

        let multi_frame = count.is_some() || slots.len() > 1;
        let slots_empty = slots.is_empty();
        let Some(st) = self.screen.get_mut(app) else {
            return;
        };

        let mut frame: Vec<ScreenContact> = match count {
            None => {
                st.expect = 0;
                st.pending.clear();
                slots.into_iter().map(|(_, c)| c).collect()
            }
            Some(n) if n > 0 => {
                st.expect = n;
                st.pending.clear();
                for (_, c) in slots {
                    if st.pending.len() < st.expect {
                        st.pending.push(c);
                    }
                }
                if st.pending.len() >= st.expect || slots_empty {
                    st.expect = 0;
                    std::mem::take(&mut st.pending)
                } else {
                    return;
                }
            }
            Some(_) if st.expect == 0 => {
                st.pending.clear();
                Vec::new()
            }
            Some(_) => {
                for (_, c) in slots {
                    if st.pending.len() < st.expect {
                        st.pending.push(c);
                    }
                }
                if st.pending.len() >= st.expect || slots_empty {
                    st.expect = 0;
                    std::mem::take(&mut st.pending)
                } else {
                    return;
                }
            }
        };

        // Ignore descriptors/reports that carry contact fields without a Tip Switch.
        if !frame.is_empty() && !frame.iter().any(|c| c.has_tip) {
            return;
        }
        frame.retain(|c| c.has_tip);

        let mut move_to: Option<(f32, f32)> = None;
        let mut pressed: Vec<Usage> = Vec::new();
        let mut active_or_hover = false;

        let mut apply_contact = |c: &ScreenContact, is_touching: bool| {
            if is_touching {
                if let (Some(x), Some(y)) = (c.x, c.y) {
                    move_to = Some((x, y));
                    pressed.push(BTN_PRIMARY);
                    if c.barrel || report_barrel {
                        pressed.push(BTN_SECONDARY);
                    }
                    active_or_hover = true;
                }
            } else if c.in_range == Some(true) && c.confident {
                if let (Some(x), Some(y)) = (c.x, c.y) {
                    move_to = Some((x, y));
                    if c.barrel || report_barrel {
                        pressed.push(BTN_SECONDARY);
                    }
                    active_or_hover = true;
                }
            }
        };

        // Serial single-slot mode: one contact with Contact Identifier per report
        // and no Contact Count. Ignore other contacts while primary is active.
        if !multi_frame && frame.len() == 1 {
            if let Some(c) = frame.first() {
                if let Some(cid) = c.id {
                    match st.primary_id {
                        Some(pid) if pid != cid => return,
                        Some(_) => {
                            let touching = c.tip && c.confident && c.x.is_some() && c.y.is_some();
                            if !touching {
                                st.primary_id = None;
                            }
                            apply_contact(c, touching);
                        }
                        None => {
                            let touching = c.tip && c.confident && c.x.is_some() && c.y.is_some();
                            if touching {
                                st.primary_id = Some(cid);
                            }
                            apply_contact(c, touching);
                        }
                    }
                } else {
                    let touching = c.tip && c.confident && c.x.is_some() && c.y.is_some();
                    apply_contact(c, touching);
                }
            }
        } else if let Some(pid) = st.primary_id {
            if let Some(c) = frame.iter().find(|c| c.id == Some(pid)) {
                let touching = c.tip && c.confident && c.x.is_some() && c.y.is_some();
                if !touching {
                    st.primary_id = None;
                }
                apply_contact(c, touching);
            } else {
                // Tracked primary contact disappeared from this frame: lift cleanly.
                st.primary_id = None;
            }
        } else if let Some(c) = frame.iter().find(|c| c.tip && c.confident && c.x.is_some() && c.y.is_some()) {
            if let Some(cid) = c.id {
                st.primary_id = Some(cid);
            }
            apply_contact(c, true);
        } else if let Some(c) = frame.iter().find(|c| c.in_range == Some(true) && c.confident && c.x.is_some() && c.y.is_some()) {
            apply_contact(c, false);
        }

        let Some(abs_slot) = self.abs.get_mut(app) else {
            return;
        };
        if active_or_hover {
            if let Some((x, y)) = move_to {
                if *abs_slot != Some((x, y)) {
                    *abs_slot = Some((x, y));
                    out.push(Input::Absolute { x, y });
                }
            }
        } else {
            // Reset cached position on lift so a subsequent touch at the same
            // coordinates still repositions the pointer before pressing.
            *abs_slot = None;
        }

        let Some(held) = self.held.get_mut(app) else {
            return;
        };
        for &u in held.iter().filter(|u| !pressed.contains(u)) {
            out.push(Input::Button { usage: u, down: false });
        }
        for &u in pressed.iter().filter(|u| !held.contains(u)) {
            out.push(Input::Button { usage: u, down: true });
        }
        *held = pressed;
    }

    fn touchpad(&mut self, app: usize, id: u8, body: &[u8], out: &mut Vec<Input>) {
        let fields: Vec<&hid::Field> = self.desc.fields.iter().filter(|f| f.app == app && f.report_id == id).collect();
        if fields.is_empty() {
            return;
        }
        let mut fingers: Vec<(u32, Contact)> = Vec::new();
        let (mut count, mut button) = (None, false);
        for f in fields {
            for k in 0..f.count {
                let Some(v) = f.value(body, k) else { return };
                let Some(u) = (if f.array { f.usage_of_index(v) } else { f.usage_at(k) }) else { continue };
                if f.collection_usage != FINGER {
                    match u {
                        CONTACT_COUNT => {
                            let clamped = usize::try_from(v.max(0))
                                .unwrap_or(MAX_TOUCH_CONTACTS)
                                .min(MAX_TOUCH_CONTACTS);
                            count = Some(clamped);
                        }
                        _ if u >> 16 == u32::from(hid::PAGE_BUTTON) => button |= v != 0,
                        _ => {}
                    }
                    continue;
                }
                let c = match fingers.iter_mut().find(|(c, _)| *c == f.collection) {
                    Some((_, c)) => c,
                    None => {
                        fingers.push((f.collection, Contact { id: 0, x: 0.0, y: 0.0, tip: false, confident: true }));
                        &mut fingers.last_mut().unwrap().1
                    }
                };
                let mm = |v: i64| (v - i64::from(f.logical_min)) as f32 * f.mm_per_unit().unwrap_or(0.1);
                match u {
                    TIP => c.tip = v != 0,
                    CONFIDENCE => c.confident = v != 0,
                    CONTACT_ID => c.id = v as u32,
                    hid::X => c.x = mm(v),
                    hid::Y => c.y = mm(v),
                    _ => {}
                }
            }
        }
        let p = &mut self.touch[app];
        match count {
            // Without a count field every report is a whole frame.
            None => *p = Pending { expect: fingers.len(), contacts: Vec::new(), button },
            Some(n) if n > 0 => *p = Pending { expect: n, contacts: Vec::new(), button },
            // A continuation report (hybrid mode), or an empty frame.
            Some(_) if p.expect == 0 => *p = Pending { expect: 0, contacts: Vec::new(), button },
            Some(_) => p.button |= button,
        }
        for (_, c) in fingers {
            if p.contacts.len() < p.expect {
                p.contacts.push(c);
            }
        }
        if p.contacts.len() >= p.expect {
            let p = std::mem::take(p);
            out.push(Input::Touch { contacts: p.contacts, button: p.button });
        }
    }

    /// A gamepad's buttons and axes, if it has a gamepad or joystick
    /// collection.
    pub fn pad_layout(&self) -> Option<PadLayout> {
        let mut l = PadLayout::default();
        let mut any = false;
        for f in self.desc.fields.iter().filter(|f| is_pad(self.desc.apps[f.app].class)) {
            any = true;
            for k in 0..f.count {
                if f.array {
                    let n = (i64::from(f.logical_max) - i64::from(f.logical_min) + 1).clamp(0, 256);
                    for v in 0..n {
                        if let Some(u) = f.usage_of_index(i64::from(f.logical_min) + v) {
                            if !l.buttons.contains(&u) {
                                l.buttons.push(u);
                            }
                        }
                    }
                    break;
                }
                let Some(u) = f.usage_at(k) else { continue };
                let list = match pad_control(f, u) {
                    PadControl::Button => &mut l.buttons,
                    PadControl::Axis | PadControl::Hat => &mut l.axes,
                    PadControl::Ignored => continue,
                };
                if !list.contains(&u) {
                    list.push(u);
                }
            }
        }
        any.then_some(l)
    }

    fn gamepad(&mut self, app: usize, id: u8, body: &[u8], out: &mut Vec<Input>) {
        let fields: Vec<&hid::Field> = self.desc.fields.iter().filter(|f| f.app == app && f.report_id == id).collect();
        if fields.is_empty() {
            return;
        }
        let mut pressed: Vec<Usage> = Vec::new();
        let mut axes: Vec<(Usage, i16)> = Vec::new();
        for f in fields {
            for k in 0..f.count {
                // A short report says nothing reliable: drop it whole.
                let Some(v) = f.value(body, k) else { return };
                if f.array {
                    if let Some(u) = f.usage_of_index(v) {
                        if !pressed.contains(&u) {
                            pressed.push(u);
                        }
                    }
                    continue;
                }
                let Some(u) = f.usage_at(k) else { continue };
                match pad_control(f, u) {
                    PadControl::Button => {
                        if v != 0 && !pressed.contains(&u) {
                            pressed.push(u);
                        }
                    }
                    PadControl::Axis => axes.push((u, scale_axis(v, f.logical_min, f.logical_max))),
                    PadControl::Hat => axes.push((u, hat_position(v, f.logical_min, f.logical_max))),
                    PadControl::Ignored => {}
                }
            }
        }
        let last = &mut self.pad[app];
        for (u, v) in axes {
            match last.iter_mut().find(|(l, _)| *l == u) {
                Some((_, old)) if *old == v => {}
                Some((_, old)) => {
                    *old = v;
                    out.push(Input::PadAxis { usage: u, value: v });
                }
                None => {
                    last.push((u, v));
                    out.push(Input::PadAxis { usage: u, value: v });
                }
            }
        }
        let held = &mut self.held[app];
        for &u in held.iter().filter(|u| !pressed.contains(u)) {
            out.push(Input::PadButton { usage: u, down: false });
        }
        for &u in pressed.iter().filter(|u| !held.contains(u)) {
            out.push(Input::PadButton { usage: u, down: true });
        }
        *held = pressed;
    }

    /// Releases for everything held: the device went away.
    pub fn release_all(&mut self, out: &mut Vec<Input>) {
        for (app, held) in self.held.iter_mut().enumerate() {
            let class = self.desc.apps[app].class;
            let pad = is_pad(class);
            if class == Class::Touch {
                if let Some(s) = self.screen.get_mut(app) {
                    *s = TouchScreen::default();
                }
                if let Some(a) = self.abs.get_mut(app) {
                    *a = None;
                }
            }
            for u in held.drain(..) {
                out.push(if pad {
                    Input::PadButton { usage: u, down: false }
                } else if u >> 16 == u32::from(hid::PAGE_BUTTON) {
                    Input::Button { usage: u, down: false }
                } else {
                    Input::Key { usage: u, down: false }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::tests::{BOOT_KEYBOARD, GAMEPAD_16BIT, GAMING_MOUSE, GENERIC_JOYSTICK, QEMU_TABLET};
    use crate::hid::usage;

    fn dec(d: &[u8]) -> Decoder {
        Decoder::new(Descriptor::parse(d).unwrap())
    }
    fn run(d: &mut Decoder, r: &[u8]) -> Vec<Input> {
        let mut v = Vec::new();
        d.report(r, &mut v);
        v
    }
    fn key(id: u16, down: bool) -> Input {
        Input::Key { usage: usage(7, id), down }
    }

    fn pad_axis(id: u16, value: i16) -> Input {
        Input::PadAxis { usage: usage(1, id), value }
    }
    fn pad_button(id: u16, down: bool) -> Input {
        Input::PadButton { usage: usage(9, id), down }
    }

    /// A generic USB joystick (DragonRise-style): four 8-bit axes, an
    /// 8-way hat with a null state, twelve buttons, vendor bits.
    #[test]
    fn joystick_axes_hat_and_buttons() {
        let mut d = dec(GENERIC_JOYSTICK);
        assert_eq!(d.descriptor().apps[0].class, Class::Joystick);
        let l = d.pad_layout().unwrap();
        assert_eq!(l.axes, vec![usage(1, 0x30), usage(1, 0x31), usage(1, 0x32), usage(1, 0x35), HAT]);
        assert_eq!(l.buttons, (1..=12).map(|b| usage(9, b)).collect::<Vec<_>>(), "vendor bits are not buttons");
        // Centred: every axis once, the hat centred (null state 0xf).
        assert_eq!(
            run(&mut d, &[0x80, 0x80, 0x80, 0x80, 0x0f, 0, 0xff, 0xff]),
            vec![pad_axis(0x30, 128), pad_axis(0x31, 128), pad_axis(0x32, 128), pad_axis(0x35, 128), Input::PadAxis { usage: HAT, value: -1 }]
        );
        // Same report again: nothing.
        assert_eq!(run(&mut d, &[0x80, 0x80, 0x80, 0x80, 0x0f, 0, 0, 0]), vec![]);
        // X hard left, hat up-right, button 1.
        assert_eq!(
            run(&mut d, &[0x00, 0x80, 0x80, 0x80, 0x11, 0, 0, 0]),
            vec![pad_axis(0x30, -32768), Input::PadAxis { usage: HAT, value: 1 }, pad_button(1, true)]
        );
        // X hard right, button 12 too, then release all.
        assert_eq!(run(&mut d, &[0xff, 0x80, 0x80, 0x80, 0x11, 0x80, 0, 0]), vec![pad_axis(0x30, 32767), pad_button(12, true)]);
        let mut out = Vec::new();
        d.release_all(&mut out);
        assert_eq!(out, vec![pad_button(1, false), pad_button(12, false)]);
        // A short report is dropped whole.
        assert_eq!(run(&mut d, &[0x00, 0x80]), vec![]);
    }

    /// A Bluetooth-style gamepad: numbered report, 16-bit sticks, 10-bit
    /// trigger and brake (Simulation page), a 1..=8 hat, fifteen buttons.
    #[test]
    fn gamepad_sticks_triggers_hat() {
        let mut d = dec(GAMEPAD_16BIT);
        assert_eq!(d.descriptor().apps[0].class, Class::Gamepad);
        let l = d.pad_layout().unwrap();
        assert_eq!(l.axes, vec![usage(1, 0x30), usage(1, 0x31), usage(1, 0x33), usage(1, 0x34), usage(1, 0x32), usage(2, 0xc5), HAT]);
        assert_eq!(l.buttons.len(), 15);
        let report = |lx: u16, z: u16, hat: u8, buttons: u16| {
            let mut r = vec![1];
            for v in [lx, 0x8000, 0x8000, 0x8000] {
                r.extend(v.to_le_bytes());
            }
            r.extend(z.to_le_bytes());
            r.extend(0u16.to_le_bytes());
            r.push(hat);
            r.extend(buttons.to_le_bytes());
            r
        };
        let first = run(&mut d, &report(0x8000, 0, 0, 0));
        assert_eq!(first.len(), 7, "every axis once: {first:?}");
        assert_eq!(first[0], pad_axis(0x30, 0));
        assert_eq!(first[4], pad_axis(0x32, -32768));
        assert_eq!(first[6], Input::PadAxis { usage: HAT, value: -1 }, "0 is outside 1..=8: centred");
        assert_eq!(
            run(&mut d, &report(0xffff, 1023, 3, 0b101)),
            vec![pad_axis(0x30, 32767), pad_axis(0x32, 32767), Input::PadAxis { usage: HAT, value: 2 }, pad_button(1, true), pad_button(3, true)]
        );
        // Another report id: not this collection's.
        assert_eq!(run(&mut d, &[2, 0, 0]), vec![]);
    }

    #[test]
    fn keys_and_modifiers_press_and_release() {
        let mut d = dec(BOOT_KEYBOARD);
        assert_eq!(run(&mut d, &[0x02, 0, 0x04, 0, 0, 0, 0, 0]), vec![key(0xe1, true), key(0x04, true)], "shift, a");
        assert_eq!(run(&mut d, &[0x02, 0, 0x04, 0x05, 0, 0, 0, 0]), vec![key(0x05, true)]);
        assert_eq!(run(&mut d, &[0, 0, 0x05, 0, 0, 0, 0, 0]), vec![key(0xe1, false), key(0x04, false)]);
        assert_eq!(run(&mut d, &[0, 0, 1, 1, 1, 1, 1, 1]), vec![], "rollover keeps the last state");
        assert_eq!(run(&mut d, &[0; 8]), vec![key(0x05, false)]);
        assert_eq!(run(&mut d, &[0; 3]), vec![], "short report");
    }

    #[test]
    fn an_nkro_bitmap_keyboard() {
        // Report 1: 8 modifier bits, then a 104-bit bitmap from usage 0.
        let desc = [
            0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x85, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01,
            0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x19, 0x00, 0x29, 0x67, 0x95, 0x68, 0x81, 0x02, 0xc0,
        ];
        let mut d = dec(&desc);
        let mut r = [0u8; 15];
        r[0] = 1;
        r[2] = 0b0001_0000; // usage 4 (a)
        r[3] = 0b0000_0001; // usage 8 (e)
        assert_eq!(run(&mut d, &r), vec![key(0x04, true), key(0x08, true)]);
    }

    #[test]
    fn the_tablet_moves_absolutely_and_scrolls() {
        let mut d = dec(QEMU_TABLET);
        let ev = run(&mut d, &[0b001, 0xff, 0x3f, 0xff, 0x7f, 0x01]);
        assert_eq!(ev[0], Input::Scroll { axis: Axis::Vertical, detents: 1 });
        let Input::Absolute { x, y } = ev[1] else { panic!("{ev:?}") };
        assert!((x - 0.5).abs() < 0.001 && (y - 1.0).abs() < 0.001);
        assert_eq!(ev[2], Input::Button { usage: usage(9, 1), down: true });
        assert_eq!(run(&mut d, &[0b001, 0xff, 0x3f, 0xff, 0x7f, 0]), vec![], "nothing changed");
    }

    #[test]
    fn a_report_protocol_mouse() {
        let mut d = dec(GAMING_MOUSE);
        let r = [1, 0x00, 0x80, 0x10, 0x00, 0xf0, 0xff, 0xff, 0x01];
        assert_eq!(
            run(&mut d, &r),
            vec![
                Input::Scroll { axis: Axis::Vertical, detents: -1 },
                Input::Scroll { axis: Axis::Horizontal, detents: 1 },
                Input::Motion { dx: 16, dy: -16 },
                Input::Button { usage: usage(9, 16), down: true },
            ]
        );
        assert_eq!(run(&mut d, &[2, 1, 2, 3]), vec![], "another report id");
        let mut out = Vec::new();
        d.release_all(&mut out);
        assert_eq!(out, vec![Input::Button { usage: usage(9, 16), down: false }]);
    }

    #[test]
    fn media_keys_through_the_same_decoder() {
        // A keyboard's second interface (consumer.rs's ARRAY descriptor).
        let desc = [
            0x05, 0x01, 0x09, 0x80, 0xa1, 0x01, 0x85, 0x01, 0x19, 0x81, 0x29, 0x83, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
            0x95, 0x03, 0x81, 0x02, 0x95, 0x05, 0x81, 0x01, 0xc0, 0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x02, 0x19,
            0x00, 0x2a, 0x3c, 0x02, 0x15, 0x00, 0x26, 0x3c, 0x02, 0x75, 0x10, 0x95, 0x01, 0x81, 0x00, 0xc0,
        ];
        let mut d = dec(&desc);
        assert_eq!(d.descriptor().classes(), vec![Class::SystemKeys, Class::MediaKeys]);
        assert_eq!(run(&mut d, &[2, 0xcd, 0]), vec![Input::Key { usage: usage(0x0c, 0xcd), down: true }]);
        assert_eq!(run(&mut d, &[2, 0, 0]), vec![Input::Key { usage: usage(0x0c, 0xcd), down: false }]);
        assert_eq!(run(&mut d, &[1, 0b010]), vec![Input::Key { usage: usage(1, 0x82), down: true }], "sleep");
    }

    /// A short item: `prefix` is the item byte with size bits 0; the
    /// size follows the value.
    fn item(d: &mut Vec<u8>, prefix: u8, v: i64) {
        let b = v.to_le_bytes();
        let n = if (-128..=127).contains(&v) || (0..=255).contains(&v) && prefix & 0xf0 != 0x10 { 1 } else if (-32768..=65535).contains(&v) { 2 } else { 4 };
        let n = if v > 127 && prefix == 0x14 { 2 } else { n };
        d.push(prefix | [0, 1, 2, 0, 3][n]);
        d.extend_from_slice(&b[..n]);
    }

    /// A Precision Touchpad: report 1, `fingers` Finger collections
    /// (confidence, tip, 4-bit id, 16-bit X/Y over 100 x 60 mm), scan
    /// time, contact count, one button.
    fn ptp(fingers: usize) -> Vec<u8> {
        let mut d = Vec::new();
        let i = |d: &mut Vec<u8>, p, v| item(d, p, v);
        i(&mut d, 0x04, 0x0d); i(&mut d, 0x08, 0x05); i(&mut d, 0xa0, 1); i(&mut d, 0x84, 1);
        for _ in 0..fingers {
            i(&mut d, 0x04, 0x0d); i(&mut d, 0x08, 0x22); i(&mut d, 0xa0, 2);
            i(&mut d, 0x14, 0); i(&mut d, 0x24, 1); i(&mut d, 0x74, 1); i(&mut d, 0x94, 1);
            i(&mut d, 0x08, 0x47); i(&mut d, 0x80, 2); i(&mut d, 0x08, 0x42); i(&mut d, 0x80, 2);
            i(&mut d, 0x94, 6); i(&mut d, 0x80, 3);
            i(&mut d, 0x74, 8); i(&mut d, 0x94, 1); i(&mut d, 0x24, 15); i(&mut d, 0x08, 0x51); i(&mut d, 0x80, 2);
            i(&mut d, 0x04, 0x01); i(&mut d, 0x74, 16); i(&mut d, 0x54, 0x0e); i(&mut d, 0x64, 0x11);
            i(&mut d, 0x34, 0); i(&mut d, 0x44, 1000); i(&mut d, 0x24, 1000); i(&mut d, 0x08, 0x30); i(&mut d, 0x80, 2);
            i(&mut d, 0x44, 600); i(&mut d, 0x24, 600); i(&mut d, 0x08, 0x31); i(&mut d, 0x80, 2);
            i(&mut d, 0x44, 0); i(&mut d, 0x54, 0); i(&mut d, 0x64, 0);
            d.push(0xc0);
        }
        i(&mut d, 0x04, 0x0d); i(&mut d, 0x74, 16); i(&mut d, 0x24, 0xffff); i(&mut d, 0x08, 0x56); i(&mut d, 0x80, 2);
        i(&mut d, 0x74, 8); i(&mut d, 0x24, 127); i(&mut d, 0x08, 0x54); i(&mut d, 0x80, 2);
        i(&mut d, 0x04, 0x09); i(&mut d, 0x08, 1); i(&mut d, 0x24, 1); i(&mut d, 0x74, 1); i(&mut d, 0x80, 2);
        i(&mut d, 0x94, 7); i(&mut d, 0x80, 3);
        d.push(0xc0);
        d
    }

    /// One finger's bytes: flags, id, X, Y (device units: 0.1 mm).
    fn finger(tip: bool, id: u8, x: u16, y: u16) -> Vec<u8> {
        let mut v = vec![u8::from(tip) << 1 | 1, id];
        v.extend_from_slice(&x.to_le_bytes());
        v.extend_from_slice(&y.to_le_bytes());
        v
    }

    #[test]
    fn a_precision_touchpad_in_parallel_and_hybrid_mode() {
        let mut d = dec(&ptp(2));
        assert_eq!(d.descriptor().classes(), vec![Class::Touchpad]);
        let (w, h) = d.pad_mm().unwrap();
        assert!((w - 100.0).abs() < 0.01 && (h - 60.0).abs() < 0.01, "{w} x {h}");
        // Parallel: both fingers in one report, count 2, button down.
        let mut r = vec![1];
        r.extend(finger(true, 3, 100, 200));
        r.extend(finger(true, 4, 500, 200));
        r.extend([0x10, 0x00, 2, 1]);
        let ev = run(&mut d, &r);
        let [Input::Touch { contacts, button: true }] = &ev[..] else { panic!("{ev:?}") };
        assert_eq!(contacts.len(), 2);
        assert_eq!((contacts[1].id, contacts[1].tip, contacts[1].confident), (4, true, true));
        assert!((contacts[1].x - 50.0).abs() < 0.01 && (contacts[1].y - 20.0).abs() < 0.01);
        // Hybrid on a one-finger-per-report pad: count 2, then the second.
        let mut d = dec(&ptp(1));
        let mut a = vec![1];
        a.extend(finger(true, 1, 10, 10));
        a.extend([0, 0, 2, 0]);
        assert_eq!(run(&mut d, &a), vec![], "waits for the second contact");
        let mut b = vec![1];
        b.extend(finger(false, 2, 20, 20));
        b.extend([0, 0, 0, 0]);
        let ev = run(&mut d, &b);
        let [Input::Touch { contacts, button: false }] = &ev[..] else { panic!("{ev:?}") };
        assert_eq!(contacts.iter().map(|c| (c.id, c.tip)).collect::<Vec<_>>(), vec![(1, true), (2, false)]);
    }

    /// A single-touch USB/I2C touchscreen: Tip Switch, In-Range, Barrel Switch,
    /// 5 bits padding, 16-bit absolute X (0..=4095) and Y (0..=4095).
    fn single_touchscreen(xmin: i64, xmax: i64, ymin: i64, ymax: i64) -> Vec<u8> {
        let mut d = Vec::new();
        let i = |d: &mut Vec<u8>, p, v| item(d, p, v);
        i(&mut d, 0x04, 0x0d); i(&mut d, 0x08, 0x04); i(&mut d, 0xa0, 1); // Touch Screen (Application)
        i(&mut d, 0x08, 0x22); i(&mut d, 0xa0, 0); // Finger (Physical)
        i(&mut d, 0x14, 0); i(&mut d, 0x24, 1); i(&mut d, 0x74, 1); i(&mut d, 0x94, 1);
        i(&mut d, 0x08, 0x42); i(&mut d, 0x80, 2); // Tip Switch (bit 0)
        i(&mut d, 0x08, 0x32); i(&mut d, 0x80, 2); // In Range (bit 1)
        i(&mut d, 0x08, 0x44); i(&mut d, 0x80, 2); // Barrel Switch (bit 2)
        i(&mut d, 0x94, 5); i(&mut d, 0x80, 3); // 5-bit constant pad
        i(&mut d, 0x04, 0x01); i(&mut d, 0x74, 16); i(&mut d, 0x94, 1);
        i(&mut d, 0x14, xmin); i(&mut d, 0x24, xmax); i(&mut d, 0x08, 0x30); i(&mut d, 0x80, 2); // X
        i(&mut d, 0x14, ymin); i(&mut d, 0x24, ymax); i(&mut d, 0x08, 0x31); i(&mut d, 0x80, 2); // Y
        d.push(0xc0);
        d.push(0xc0);
        d
    }

    /// A multi-touch USB/I2C touchscreen (Windows Precision Touchscreen shape):
    /// report id 1, `fingers` Finger collections (Confidence, Tip, In-Range,
    /// Contact ID, 16-bit X 0..=1919, 16-bit Y 0..=1079), Scan Time, and
    /// optional Contact Count.
    fn multi_touchscreen(fingers: usize, with_contact_count: bool) -> Vec<u8> {
        let mut d = Vec::new();
        let i = |d: &mut Vec<u8>, p, v| item(d, p, v);
        i(&mut d, 0x04, 0x0d); i(&mut d, 0x08, 0x04); i(&mut d, 0xa0, 1); i(&mut d, 0x84, 1);
        for _ in 0..fingers {
            i(&mut d, 0x04, 0x0d); i(&mut d, 0x08, 0x22); i(&mut d, 0xa0, 2);
            i(&mut d, 0x14, 0); i(&mut d, 0x24, 1); i(&mut d, 0x74, 1); i(&mut d, 0x94, 1);
            i(&mut d, 0x08, 0x47); i(&mut d, 0x80, 2); // Confidence (bit 0)
            i(&mut d, 0x08, 0x42); i(&mut d, 0x80, 2); // Tip Switch (bit 1)
            i(&mut d, 0x08, 0x32); i(&mut d, 0x80, 2); // In Range (bit 2)
            i(&mut d, 0x94, 5); i(&mut d, 0x80, 3); // 5-bit pad
            i(&mut d, 0x74, 8); i(&mut d, 0x94, 1); i(&mut d, 0x24, 255); i(&mut d, 0x08, 0x51); i(&mut d, 0x80, 2); // Contact ID
            i(&mut d, 0x04, 0x01); i(&mut d, 0x74, 16); i(&mut d, 0x94, 1);
            i(&mut d, 0x14, 0); i(&mut d, 0x24, 1919); i(&mut d, 0x08, 0x30); i(&mut d, 0x80, 2); // X
            i(&mut d, 0x14, 0); i(&mut d, 0x24, 1079); i(&mut d, 0x08, 0x31); i(&mut d, 0x80, 2); // Y
            d.push(0xc0);
        }
        i(&mut d, 0x04, 0x0d); i(&mut d, 0x74, 16); i(&mut d, 0x24, 0xffff); i(&mut d, 0x08, 0x56); i(&mut d, 0x80, 2); // Scan Time
        if with_contact_count {
            i(&mut d, 0x74, 8); i(&mut d, 0x24, 127); i(&mut d, 0x08, 0x54); i(&mut d, 0x80, 2); // Contact Count
        }
        d.push(0xc0);
        d
    }

    fn mt_contact(confident: bool, tip: bool, in_range: bool, id: u8, x: u16, y: u16) -> Vec<u8> {
        let flags = u8::from(confident) | (u8::from(tip) << 1) | (u8::from(in_range) << 2);
        let mut v = vec![flags, id];
        v.extend_from_slice(&x.to_le_bytes());
        v.extend_from_slice(&y.to_le_bytes());
        v
    }

    fn single_report(tip: bool, in_range: bool, barrel: bool, x: u16, y: u16) -> [u8; 5] {
        let flags = u8::from(tip) | (u8::from(in_range) << 1) | (u8::from(barrel) << 2);
        let xb = x.to_le_bytes();
        let yb = y.to_le_bytes();
        [flags, xb[0], xb[1], yb[0], yb[1]]
    }

    fn assert_abs(ev: &Input, ex: f32, ey: f32) {
        let Input::Absolute { x, y } = *ev else { panic!("expected Absolute, got {ev:?}") };
        assert!((x - ex).abs() < 0.002 && (y - ey).abs() < 0.002, "got ({x}, {y}), expected ({ex}, {ey})");
    }

    #[test]
    fn single_touchscreen_down_drag_lift_hover_and_barrel() {
        let mut d = dec(&single_touchscreen(0, 4095, 0, 4095));
        assert_eq!(d.descriptor().classes(), vec![Class::Touch]);
        assert!(d.decodes_anything(), "Class::Touch must be decoded");

        // Touch down at centre: Absolute FIRST, then primary button down.
        let ev = run(&mut d, &single_report(true, true, false, 2048, 1024));
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 2048.0 / 4095.0, 1024.0 / 4095.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });

        // Steady report at same coordinates: deduplicated, nothing emitted.
        assert_eq!(run(&mut d, &single_report(true, true, false, 2048, 1024)), vec![]);

        // Drag to bottom-right: only Absolute emitted while button stays held.
        let ev = run(&mut d, &single_report(true, true, false, 4095, 4095));
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_abs(&ev[0], 1.0, 1.0);

        // Lift with zeroed (0, 0) coordinates and in_range=false: releases
        // primary button WITHOUT jumping cursor back to (0, 0).
        let ev = run(&mut d, &single_report(false, false, false, 0, 0));
        assert_eq!(ev, vec![Input::Button { usage: BTN_PRIMARY, down: false }]);

        // Second tap at the exact same coordinates (4095, 4095) must still emit
        // Absolute before pressing (in case another pointer moved the cursor).
        let ev = run(&mut d, &single_report(true, true, false, 4095, 4095));
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 1.0, 1.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });

        // Lift to hover (in_range=true, tip=false) + barrel switch down.
        let ev = run(&mut d, &single_report(false, true, true, 1024, 2048));
        assert_eq!(ev.len(), 3, "{ev:?}");
        assert_abs(&ev[0], 1024.0 / 4095.0, 2048.0 / 4095.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: false });
        assert_eq!(ev[2], Input::Button { usage: BTN_SECONDARY, down: true });

        // Leave range: releases barrel switch, no jump to (0, 0).
        let ev = run(&mut d, &single_report(false, false, false, 0, 0));
        assert_eq!(ev, vec![Input::Button { usage: BTN_SECONDARY, down: false }]);
    }

    #[test]
    fn multi_touchscreen_parallel_tracks_primary_contact() {
        let mut d = dec(&multi_touchscreen(2, true));
        assert_eq!(d.descriptor().classes(), vec![Class::Touch]);
        assert!(d.decodes_anything());

        // Finger 5 lands at (960, 540), count = 1.
        let mut r = vec![1];
        r.extend(mt_contact(true, true, true, 5, 960, 540));
        r.extend(mt_contact(false, false, false, 0, 0, 0));
        r.extend([0x01, 0x00, 1]);
        let ev = run(&mut d, &r);
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 960.0 / 1919.0, 540.0 / 1079.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });

        // Second finger 6 lands at (100, 100) while primary finger 5 drags to (1200, 540)
        // — even if finger 5 moves to slot 1!
        let mut r = vec![1];
        r.extend(mt_contact(true, true, true, 6, 100, 100));
        r.extend(mt_contact(true, true, true, 5, 1200, 540));
        r.extend([0x02, 0x00, 2]);
        let ev = run(&mut d, &r);
        assert_eq!(ev.len(), 1, "must keep tracking primary id 5, not jump to id 6: {ev:?}");
        assert_abs(&ev[0], 1200.0 / 1919.0, 540.0 / 1079.0);

        // Primary finger 5 lifts while finger 6 stays down: releases cleanly without teleporting.
        let mut r = vec![1];
        r.extend(mt_contact(true, true, true, 6, 100, 100));
        r.extend(mt_contact(true, false, false, 5, 1200, 540));
        r.extend([0x03, 0x00, 2]);
        assert_eq!(run(&mut d, &r), vec![Input::Button { usage: BTN_PRIMARY, down: false }]);

        // Palm (confidence=false) is ignored when idle.
        let mut r = vec![1];
        r.extend(mt_contact(false, true, true, 7, 500, 500));
        r.extend(mt_contact(false, false, false, 0, 0, 0));
        r.extend([0x04, 0x00, 1]);
        assert_eq!(run(&mut d, &r), vec![]);

        // New touch down, then Contact Count = 0 releases cleanly.
        let mut r = vec![1];
        r.extend(mt_contact(true, true, true, 8, 1919, 0));
        r.extend(mt_contact(false, false, false, 0, 0, 0));
        r.extend([0x05, 0x00, 1]);
        let ev = run(&mut d, &r);
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 1.0, 0.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });

        let mut r = vec![1];
        r.extend(mt_contact(false, false, false, 0, 0, 0));
        r.extend(mt_contact(false, false, false, 0, 0, 0));
        r.extend([0x06, 0x00, 0]);
        assert_eq!(run(&mut d, &r), vec![Input::Button { usage: BTN_PRIMARY, down: false }]);
    }

    #[test]
    fn multi_touchscreen_hybrid_and_serial_modes() {
        // Hybrid: 1 Finger slot per report, Contact Count = 2 across two reports.
        let mut d = dec(&multi_touchscreen(1, true));
        let mut a = vec![1];
        a.extend(mt_contact(true, true, true, 1, 960, 540));
        a.extend([0x01, 0x00, 2]);
        assert_eq!(run(&mut d, &a), vec![], "waits for continuation report");

        let mut b = vec![1];
        b.extend(mt_contact(true, true, true, 2, 100, 100));
        b.extend([0x01, 0x00, 0]);
        let ev = run(&mut d, &b);
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 960.0 / 1919.0, 540.0 / 1079.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });

        // Device disappears mid-touch: release_all lifts primary button and resets state.
        let mut out = Vec::new();
        d.release_all(&mut out);
        assert_eq!(out, vec![Input::Button { usage: BTN_PRIMARY, down: false }]);

        // Serial mode: 1 Finger slot, Contact ID, no Contact Count.
        let mut d = dec(&multi_touchscreen(1, false));
        let mut s1 = vec![1];
        s1.extend(mt_contact(true, true, true, 10, 480, 270));
        s1.extend([0x01, 0x00]);
        let ev = run(&mut d, &s1);
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 480.0 / 1919.0, 270.0 / 1079.0);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });

        // Secondary finger 11 arrives in serial mode: ignored while finger 10 is down.
        let mut s2 = vec![1];
        s2.extend(mt_contact(true, true, true, 11, 1800, 900));
        s2.extend([0x02, 0x00]);
        assert_eq!(run(&mut d, &s2), vec![]);

        // Primary finger 10 lifts: releases cleanly.
        let mut s3 = vec![1];
        s3.extend(mt_contact(true, false, false, 10, 480, 270));
        s3.extend([0x03, 0x00]);
        assert_eq!(run(&mut d, &s3), vec![Input::Button { usage: BTN_PRIMARY, down: false }]);
    }

    #[test]
    fn hostile_and_malformed_touchscreens_never_panic() {
        // 1. logical_max == logical_min (both 0, and both 500) and inverted range (max < min).
        for (xmin, xmax, ymin, ymax) in [(0, 0, 0, 4095), (500, 500, 500, 500), (1000, 100, 0, 4095)] {
            let mut d = dec(&single_touchscreen(xmin, xmax, ymin, ymax));
            assert!(d.decodes_anything());
            assert_eq!(run(&mut d, &single_report(true, true, false, 500, 500)), vec![]);
            assert_eq!(run(&mut d, &single_report(false, false, false, 0, 0)), vec![]);
        }

        // 2. Zero-width report (Report Size = 0 / constant-only touchscreen).
        let mut zero_width = Vec::new();
        item(&mut zero_width, 0x04, 0x0d);
        item(&mut zero_width, 0x08, 0x04);
        item(&mut zero_width, 0xa0, 1);
        item(&mut zero_width, 0x74, 0); // Report Size 0
        item(&mut zero_width, 0x94, 0); // Report Count 0
        item(&mut zero_width, 0x08, 0x42);
        item(&mut zero_width, 0x80, 2);
        zero_width.push(0xc0);
        let mut d = dec(&zero_width);
        assert_eq!(d.descriptor().classes(), vec![Class::Touch]);
        assert!(d.decodes_anything());
        assert_eq!(run(&mut d, &[]), vec![]);
        assert_eq!(run(&mut d, &[0xff, 0xff, 0xff]), vec![]);

        // 3. Missing Tip Switch (Touch Screen with only X and Y).
        let mut no_tip = Vec::new();
        item(&mut no_tip, 0x04, 0x0d);
        item(&mut no_tip, 0x08, 0x04);
        item(&mut no_tip, 0xa0, 1);
        item(&mut no_tip, 0x04, 0x01);
        item(&mut no_tip, 0x14, 0);
        item(&mut no_tip, 0x24, 4095);
        item(&mut no_tip, 0x74, 16);
        item(&mut no_tip, 0x94, 1);
        item(&mut no_tip, 0x08, 0x30);
        item(&mut no_tip, 0x80, 2);
        item(&mut no_tip, 0x08, 0x31);
        item(&mut no_tip, 0x80, 2);
        no_tip.push(0xc0);
        let mut d = dec(&no_tip);
        assert_eq!(d.descriptor().classes(), vec![Class::Touch]);
        assert_eq!(run(&mut d, &[0x00, 0x08, 0x00, 0x04]), vec![], "missing Tip Switch is ignored");

        // 4. Truncated reports do not panic and preserve active button state.
        let mut d = dec(&single_touchscreen(0, 4095, 0, 4095));
        let ev = run(&mut d, &single_report(true, true, false, 1000, 2000));
        assert_eq!(ev.len(), 2);
        for truncated in [&[][..], &[0x03][..], &[0x03, 0x00][..], &[0x03, 0x00, 0x01, 0x02][..]] {
            assert_eq!(run(&mut d, truncated), vec![], "truncated report must not emit or release");
        }
        // Valid lift afterward still releases cleanly.
        assert_eq!(run(&mut d, &single_report(false, false, false, 0, 0)), vec![Input::Button { usage: BTN_PRIMARY, down: false }]);

        // 5. Hostile oversized Contact Count (255) on a 1-slot descriptor stays bounded.
        let mut d = dec(&multi_touchscreen(1, true));
        let mut bad_count = vec![1];
        bad_count.extend(mt_contact(true, true, true, 1, 500, 500));
        bad_count.extend([0x00, 0x00, 0xff]);
        let _ = run(&mut d, &bad_count);
        assert!(d.screen[0].expect <= MAX_TOUCH_CONTACTS);
        assert!(d.screen[0].pending.len() <= MAX_TOUCH_CONTACTS);

        // 6. Direct-in-Application single-touch descriptor (no Finger sub-collection)
        // with non-zero logical_min (100..=1100).
        let mut flat = Vec::new();
        item(&mut flat, 0x04, 0x0d);
        item(&mut flat, 0x08, 0x04);
        item(&mut flat, 0xa0, 1);
        item(&mut flat, 0x14, 0); item(&mut flat, 0x24, 1); item(&mut flat, 0x74, 1); item(&mut flat, 0x94, 1);
        item(&mut flat, 0x08, 0x42); item(&mut flat, 0x80, 2); // Tip Switch
        item(&mut flat, 0x94, 7); item(&mut flat, 0x80, 3);
        item(&mut flat, 0x04, 0x01); item(&mut flat, 0x74, 16); item(&mut flat, 0x94, 1);
        item(&mut flat, 0x14, 100); item(&mut flat, 0x24, 1100); item(&mut flat, 0x08, 0x30); item(&mut flat, 0x80, 2);
        item(&mut flat, 0x14, 200); item(&mut flat, 0x24, 1200); item(&mut flat, 0x08, 0x31); item(&mut flat, 0x80, 2);
        flat.push(0xc0);
        let mut d = dec(&flat);
        let ev = run(&mut d, &[1, 0x58, 0x02, 0xbc, 0x02]); // x=600 -> 0.5, y=700 -> 0.5
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_abs(&ev[0], 0.5, 0.5);
        assert_eq!(ev[1], Input::Button { usage: BTN_PRIMARY, down: true });
    }

    #[test]
    fn pad_mm_extreme_logical_range_does_not_overflow() {
        let desc = Descriptor {
            apps: vec![hid::App { usage: hid::usage(hid::PAGE_DIGITIZER, 5), class: Class::Touchpad }],
            fields: vec![
                hid::Field {
                    app: 0,
                    report_id: 0,
                    bit: 0,
                    size: 32,
                    count: 1,
                    array: false,
                    relative: false,
                    usages: vec![hid::X],
                    usage_min: 0,
                    usage_max: 0,
                    logical_min: -1,
                    logical_max: i32::MAX,
                    physical_min: 0,
                    physical_max: 1000,
                    unit: 0x11,
                    unit_exponent: -1,
                    collection: 1,
                    collection_usage: FINGER,
                },
                hid::Field {
                    app: 0,
                    report_id: 0,
                    bit: 32,
                    size: 32,
                    count: 1,
                    array: false,
                    relative: false,
                    usages: vec![hid::Y],
                    usage_min: 0,
                    usage_max: 0,
                    logical_min: -1,
                    logical_max: i32::MAX,
                    physical_min: 0,
                    physical_max: 600,
                    unit: 0x11,
                    unit_exponent: -1,
                    collection: 1,
                    collection_usage: FINGER,
                },
            ],
            numbered: false,
        };
        let dec = Decoder::new(desc);
        let (w, h) = dec.pad_mm().unwrap();
        assert!(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
    }

    #[test]
    fn touchpad_oversized_contact_count_is_clamped() {
        let mut d = dec(&ptp(1));
        let mut a = vec![1];
        a.extend(finger(true, 1, 10, 10));
        a.extend([0, 0, 127, 0]);
        assert_eq!(run(&mut d, &a), vec![]);
        assert_eq!(d.touch[0].expect, MAX_TOUCH_CONTACTS);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_scale_axis_and_hat_position_bounds() {
        let v: i64 = kani::any();
        let lo: i32 = kani::any();
        let hi: i32 = kani::any();
        kani::assume(hi > lo);
        let scaled = scale_axis(v, lo, hi);
        assert!((-32768..=32767).contains(&scaled));
        let hat = hat_position(v, lo, hi);
        assert!(hat == -1 || (0..=7).contains(&hat));
    }

    #[kani::proof]
    fn prove_normalize_abs_bounds() {
        let v: i64 = kani::any();
        let lo: i32 = kani::any();
        let hi: i32 = kani::any();
        match normalize_abs(v, lo, hi) {
            None => { assert!(hi <= lo); }
            Some(x) => {
                assert!(hi > lo);
                assert!(x.is_finite());
                assert!((0.0..=1.0).contains(&x));
            }
        }
    }

    #[kani::proof]
    fn prove_pad_control_and_phantom_invariants() {
        let u: Usage = kani::any();
        let relative: bool = kani::any();
        let lmin: i32 = kani::any();
        let lmax: i32 = kani::any();
        let f = hid::Field {
            app: 0,
            report_id: 0,
            bit: 0,
            size: 8,
            count: 1,
            array: false,
            relative,
            usages: Vec::new(),
            usage_min: u,
            usage_max: u,
            logical_min: lmin,
            logical_max: lmax,
            physical_min: 0,
            physical_max: 0,
            unit: 0,
            unit_exponent: 0,
            collection: 0,
            collection_usage: 0,
        };
        let ctrl = pad_control(&f, u);
        if relative || (u & 0xffff) == 0 {
            assert!(ctrl == PadControl::Ignored);
        }
        if phantom(u) {
            assert_eq!((u >> 16) as u16, hid::PAGE_KEYBOARD);
            assert!((1..=3).contains(&(u & 0xffff)));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_pointer_field_value_and_normalize_no_panic() {
        let size: u32 = kani::any();
        kani::assume((1..=8).contains(&size));
        let lmin: i32 = kani::any();
        let lmax: i32 = kani::any();
        let f = hid::Field {
            app: 0,
            report_id: 0,
            bit: 0,
            size,
            count: 1,
            array: kani::any(),
            relative: kani::any(),
            usages: Vec::new(),
            usage_min: hid::X,
            usage_max: hid::Y,
            logical_min: lmin,
            logical_max: lmax,
            physical_min: 0,
            physical_max: 0,
            unit: 0,
            unit_exponent: 0,
            collection: 0,
            collection_usage: 0,
        };
        let report: [u8; 2] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= report.len());
        if let Some(v) = f.value(&report[..len], 0) {
            if f.array {
                let _ = f.usage_of_index(v);
            } else if let Some(u) = f.usage_at(0) {
                if !f.relative && (u == hid::X || u == hid::Y) {
                    if let Some(norm) = normalize_abs(v, f.logical_min, f.logical_max) {
                        assert!(norm.is_finite() && (0.0..=1.0).contains(&norm));
                    }
                }
            }
        }
    }
}
