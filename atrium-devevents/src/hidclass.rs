//! Which HID devices are input and which are identity devices
//! (sigillum.md §5.1), decided from the kernel's own words.
//!
//! `hidbus(4)` adds one child per top-level collection of a device's
//! report descriptor and reports each to devd with its usage
//! (`hidbus_child_pnpinfo`): an attached collection as
//! `+hkbd0 at index=0 page=0x0001 usage=0x0006 ... on hidbus0`, one with no
//! driver (a FIDO collection has none) as
//! `? at index=1 page=0xf1d0 usage=0x0001 ... on hidbus2`. The kernel parsed
//! the descriptor; nothing here reads a device byte.
//!
//! `hidraw(4)` is one more child of the same `hidbus`, added by its
//! identify method *after* the collection children and attached after
//! them, so by the time `+hidrawN ... on hidbusM` arrives every collection
//! of `hidbusM` has been reported (`hidbus_attach_children`,
//! `sys/dev/hid/hidbus.c`, read 2026-11-13). The classifier still fails
//! closed: a `hidraw` whose bus reported no collection is `Unknown`, and
//! an `Unknown` node stays hidden from everyone.
//!
//! On FreeBSD 15 and later, `u2f(4)` attaches to a FIDO collection (it
//! names itself `uhid` for old software, `/dev/u2f/N` with a `uhidN`
//! alias) and turns off the bus's read-ahead, after which the `hidraw`
//! node of that bus sees only the first report of each answer. A FIDO
//! key with a `u2f` driver is driven through `/dev/u2f/N`; one without
//! (the module not loaded) through its `hidraw` node.

use std::collections::HashMap;

/// FIDO Alliance usage page (CTAP 2.1 §11.2.8.1).
pub const PAGE_FIDO: u16 = 0xF1D0;

/// One devd line about a HID device, reduced to what classification needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A top-level collection of `hidbus` (attached or not). `u2f`: the
    /// unit of the `u2f(4)` driver attached to it, if that is its driver.
    Collection { hidbus: u32, page: u16, usage: u16, vendor: u16, product: u16, u2f: Option<u32> },
    /// `hidrawN` attached on `hidbusM`.
    HidrawAttached { hidraw: u32, hidbus: u32 },
    HidrawDetached { hidraw: u32 },
    /// The bus itself went away (the device was unplugged).
    HidbusDetached { hidbus: u32 },
}

fn unit(name: &str, prefix: &str) -> Option<u32> {
    let n = name.strip_prefix(prefix)?;
    if n.is_empty() || n.len() > 6 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

fn hex16(v: &str) -> Option<u16> {
    let h = v.strip_prefix("0x")?;
    if h.is_empty() {
        return None;
    }
    let mut acc: u16 = 0;
    for &b in h.as_bytes() {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        acc = acc.checked_mul(16)?.checked_add(u16::from(d))?;
    }
    Some(acc)
}

fn split_once_ascii<'a>(s: &'a str, sep: &[u8]) -> Option<(&'a str, &'a str)> {
    let pos = s.as_bytes().windows(sep.len()).position(|w| w == sep)?;
    Some((&s[..pos], &s[pos + sep.len()..]))
}

fn rsplit_once_ascii<'a>(s: &'a str, sep: &[u8]) -> Option<(&'a str, &'a str)> {
    let pos = s.as_bytes().windows(sep.len()).rposition(|w| w == sep)?;
    Some((&s[..pos], &s[pos + sep.len()..]))
}

fn parse_hid_fields(fields: &str) -> Option<(u16, u16, u16, u16)> {
    let mut page = None;
    let mut usage = None;
    let mut vendor = 0;
    let mut product = 0;
    let fb = fields.as_bytes();
    let mut i = 0;
    let mut start = None;
    let mut eq_pos = None;
    while i <= fb.len() {
        if i == fb.len() || fb[i].is_ascii_whitespace() {
            if let (Some(s), Some(eq)) = (start.take(), eq_pos.take()) {
                let k = &fields[s..eq];
                let v = &fields[eq + 1..i];
                match k {
                    "page" => page = hex16(v),
                    "usage" => usage = hex16(v),
                    "vendor" => vendor = hex16(v).unwrap_or(0),
                    "product" => product = hex16(v).unwrap_or(0),
                    _ => {}
                }
            } else {
                start = None;
                eq_pos = None;
            }
        } else if start.is_none() {
            start = Some(i);
            eq_pos = None;
        } else if fb[i] == b'=' && eq_pos.is_none() {
            eq_pos = Some(i);
        }
        i += 1;
    }
    Some((page?, usage?, vendor, product))
}

enum HidHeader<'a> {
    Done(Notice),
    Collection { kind: u8, what: &'a str, fields: &'a str, hidbus: u32 },
}

fn parse_hid_header(line: &str) -> Option<HidHeader<'_>> {
    let mut b = line.as_bytes();
    while let Some(&last) = b.last() {
        if last == b'\0' || last == b'\n' {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    let line = &line[..b.len()];
    let kind = *b.first()?;
    if !matches!(kind, b'+' | b'-' | b'?') {
        return None;
    }
    let (what, rest) = split_once_ascii(&line[1..], b" at ")?;
    let (fields, parent) = rsplit_once_ascii(rest, b" on ")?;
    let parent = parent.trim_ascii();
    if kind == b'-' {
        if let Some(b) = unit(what, "hidbus") {
            return Some(HidHeader::Done(Notice::HidbusDetached { hidbus: b }));
        }
        if let Some(r) = unit(what, "hidraw") {
            return Some(HidHeader::Done(Notice::HidrawDetached { hidraw: r }));
        }
        return None;
    }
    let hidbus = unit(parent, "hidbus")?;
    if let Some(r) = unit(what, "hidraw") {
        return if kind == b'+' { Some(HidHeader::Done(Notice::HidrawAttached { hidraw: r, hidbus })) } else { None };
    }
    Some(HidHeader::Collection { kind, what, fields, hidbus })
}

/// Parse one devd line. Anything that is not about a HID device is `None`.
pub fn parse(line: &str) -> Option<Notice> {
    match parse_hid_header(line)? {
        HidHeader::Done(n) => Some(n),
        HidHeader::Collection { kind, what, fields, hidbus } => {
            let (page, usage, vendor, product) = parse_hid_fields(fields)?;
            // u2f(4)'s driver name is `uhid` (or `uf2`, built without the alias).
            let u2f = (kind == b'+' && page == PAGE_FIDO).then(|| unit(what, "uhid").or_else(|| unit(what, "uf2")).or_else(|| unit(what, "u2f"))).flatten();
            Some(Notice::Collection { hidbus, page, usage, vendor, product, u2f })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidKind {
    /// Keyboards, pointers, gamepads...: Tactus's (ruleset 26).
    Input,
    /// Has a FIDO collection: Sigillum's (ruleset 27). A device that also
    /// has input collections on the same interface goes here too, and its
    /// input part does not work (sigillum.md §5.1, item 4).
    Identity,
    /// No collection was reported for its bus: shown to nobody.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Unhide `hidrawN` for the owner of this kind.
    Attach { hidraw: u32, hidbus: u32, kind: HidKind, vendor: u16, product: u16, mixed: bool, u2f: Option<u32> },
    /// `hidrawN` is gone: drop its per-node rule and its driver.
    Detach { hidraw: u32 },
}

/// Collects collection notices per bus and decides at the `hidraw` attach.
#[derive(Debug, Default)]
pub struct Classifier {
    buses: HashMap<u32, Vec<(u16, u16, u16, u16, Option<u32>)>>,
}

/// Collections remembered per bus, at most (a descriptor with more is odd;
/// the extra ones are ignored, and FIDO in them would be missed, so a bus
/// that overflows is classified `Unknown`).
pub const MAX_COLLECTIONS: usize = 32;
/// Buses tracked at once.
pub const MAX_BUSES: usize = 256;

impl Classifier {
    /// The usage pages of `hidbus`'s top-level collections reported so far,
    /// or `None` if none were or there were more than [`MAX_COLLECTIONS`]
    /// (the bus then classifies `Unknown`). Read it before feeding the
    /// bus's `hidraw` attach.
    pub fn pages(&self, hidbus: u32) -> Option<Vec<u16>> {
        let t = self.buses.get(&hidbus)?;
        if t.is_empty() || t.len() > MAX_COLLECTIONS {
            return None;
        }
        Some(t.iter().map(|c| c.0).collect())
    }

    pub fn feed(&mut self, n: Notice) -> Option<Decision> {
        match n {
            Notice::Collection { hidbus, page, usage, vendor, product, u2f } => {
                if self.buses.len() >= MAX_BUSES && !self.buses.contains_key(&hidbus) {
                    return None;
                }
                let v = self.buses.entry(hidbus).or_default();
                if v.len() <= MAX_COLLECTIONS {
                    v.push((page, usage, vendor, product, u2f));
                }
                None
            }
            Notice::HidrawAttached { hidraw, hidbus } => {
                let tlcs = self.buses.get(&hidbus).map(Vec::as_slice).unwrap_or(&[]);
                let (vendor, product) = tlcs.first().map(|t| (t.2, t.3)).unwrap_or((0, 0));
                let fido = tlcs.iter().any(|t| t.0 == PAGE_FIDO);
                let other = tlcs.iter().any(|t| t.0 != PAGE_FIDO);
                let kind = if tlcs.is_empty() || tlcs.len() > MAX_COLLECTIONS {
                    HidKind::Unknown
                } else if fido {
                    HidKind::Identity
                } else {
                    HidKind::Input
                };
                let u2f = tlcs.iter().find_map(|t| t.4);
                Some(Decision::Attach { hidraw, hidbus, kind, vendor, product, mixed: fido && other, u2f })
            }
            Notice::HidrawDetached { hidraw } => Some(Decision::Detach { hidraw }),
            Notice::HidbusDetached { hidbus } => {
                self.buses.remove(&hidbus);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<Decision> {
        let mut c = Classifier::default();
        lines.iter().filter_map(|l| parse(l)).filter_map(|n| c.feed(n)).collect()
    }

    #[test]
    fn parses_kernel_lines() {
        assert_eq!(
            parse("? at index=1 page=0xf1d0 usage=0x0001 bus=0x03 vendor=0x1050 product=0x0407 version=0x0526 on hidbus2\n"),
            Some(Notice::Collection { hidbus: 2, page: 0xf1d0, usage: 1, vendor: 0x1050, product: 0x0407, u2f: None })
        );
        assert_eq!(
            parse("+hkbd0 at index=0 page=0x0001 usage=0x0006 bus=0x03 vendor=0x0627 product=0x0001 version=0x0000 on hidbus0"),
            Some(Notice::Collection { hidbus: 0, page: 1, usage: 6, vendor: 0x0627, product: 1, u2f: None })
        );
        assert_eq!(
            parse("+hidraw2 at index=255 page=0x0000 usage=0x0000 bus=0x03 vendor=0x1050 product=0x0407 version=0x0526 on hidbus2"),
            Some(Notice::HidrawAttached { hidraw: 2, hidbus: 2 })
        );
        assert_eq!(parse("-hidbus2 at  on usbhid1"), Some(Notice::HidbusDetached { hidbus: 2 }));
        assert_eq!(parse("-hidraw2 at index=255 on hidbus2"), Some(Notice::HidrawDetached { hidraw: 2 }));
        assert_eq!(parse("+ugen0.4 at port=4 on usbus0"), None);
        assert_eq!(parse("!system=DEVFS subsystem=CDEV type=CREATE cdev=hidraw0"), None);
        // A name that only looks like ours.
        assert_eq!(parse("+hidrawx at page=0x0001 usage=0x0002 on hidbus0"), Some(Notice::Collection { hidbus: 0, page: 1, usage: 2, vendor: 0, product: 0, u2f: None }));
        assert_eq!(parse("? at page=0xf1d0 usage=0x0001 on hidbusX"), None);
        // u2f(4) attached to a FIDO collection: its unit; not for others.
        assert_eq!(
            parse("+uhid0 at index=0 page=0xf1d0 usage=0x0001 bus=0x03 vendor=0x46f4 product=0x0005 on hidbus1"),
            Some(Notice::Collection { hidbus: 1, page: 0xf1d0, usage: 1, vendor: 0x46f4, product: 5, u2f: Some(0) })
        );
        assert!(matches!(parse("+uhid3 at index=0 page=0x0001 usage=0x0006 on hidbus1"), Some(Notice::Collection { u2f: None, .. })));
    }

    #[test]
    fn yubikey_style_device() {
        // Separate USB interfaces: keyboard (OTP) on hidbus3, FIDO on hidbus4.
        let d = run(&[
            "+hkbd1 at index=0 page=0x0001 usage=0x0006 vendor=0x1050 product=0x0407 on hidbus3",
            "+hidraw3 at index=255 page=0x0000 usage=0x0000 on hidbus3",
            "? at index=0 page=0xf1d0 usage=0x0001 vendor=0x1050 product=0x0407 on hidbus4",
            "+hidraw4 at index=255 page=0x0000 usage=0x0000 on hidbus4",
        ]);
        assert_eq!(
            d,
            vec![
                Decision::Attach { hidraw: 3, hidbus: 3, kind: HidKind::Input, vendor: 0x1050, product: 0x0407, mixed: false, u2f: None },
                Decision::Attach { hidraw: 4, hidbus: 4, kind: HidKind::Identity, vendor: 0x1050, product: 0x0407, mixed: false, u2f: None },
            ]
        );
    }

    #[test]
    fn mixed_unknown_and_replug() {
        let d = run(&[
            "+hkbd2 at index=0 page=0x0001 usage=0x0006 on hidbus5",
            "? at index=1 page=0xf1d0 usage=0x0001 on hidbus5",
            "+hidraw5 at  on hidbus5",
            "+hidraw6 at  on hidbus6",
            "-hidraw5 at  on hidbus5",
            "-hidbus5 at  on usbhid2",
            // Unit 5 reused by a mouse: the old FIDO collection is forgotten.
            "+hms0 at index=0 page=0x0001 usage=0x0002 on hidbus5",
            "+hidraw5 at  on hidbus5",
        ]);
        assert!(matches!(d[0], Decision::Attach { hidraw: 5, kind: HidKind::Identity, mixed: true, .. }));
        assert!(matches!(d[1], Decision::Attach { hidraw: 6, kind: HidKind::Unknown, .. }));
        assert_eq!(d[2], Decision::Detach { hidraw: 5 });
        assert!(matches!(d[3], Decision::Attach { hidraw: 5, kind: HidKind::Input, .. }));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_hidclass_unit_and_hex16_no_panic() {
        let raw: [u8; 8] = kani::any();
        for &b in &raw {
            kani::assume(b < 0x80);
        }
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        // SAFETY: all bytes are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if let Some(u) = unit(s, "hidbus") {
            assert!(u < 1_000_000);
        }
        if let Some(u) = unit(s, "hidraw") {
            assert!(u < 1_000_000);
        }
        let _ = hex16(s);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_hidclass_parse_header_no_panic_and_bounds() {
        let raw: [u8; 8] = kani::any();
        for &b in &raw {
            kani::assume(b < 0x80);
        }
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        // SAFETY: all bytes in `raw` are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if let Some(hdr) = parse_hid_header(s) {
            match hdr {
                HidHeader::Done(Notice::HidrawAttached { hidraw, hidbus }) => {
                    assert!(hidraw < 1_000_000);
                    assert!(hidbus < 1_000_000);
                }
                HidHeader::Done(Notice::HidrawDetached { hidraw }) => {
                    assert!(hidraw < 1_000_000);
                }
                HidHeader::Done(Notice::HidbusDetached { hidbus }) => {
                    assert!(hidbus < 1_000_000);
                }
                HidHeader::Done(Notice::Collection { .. }) => unreachable!(),
                HidHeader::Collection { kind, hidbus, .. } => {
                    assert!(matches!(kind, b'+' | b'?'));
                    assert!(hidbus < 1_000_000);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_hidclass_parse_no_panic_and_bounds() {
        let raw: [u8; 3] = kani::any();
        for &b in &raw {
            kani::assume(b < 0x80);
        }
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        // SAFETY: all bytes in `raw` are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        assert!(parse(s).is_none());
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_hidclass_parse_fields_no_panic() {
        let raw: [u8; 3] = kani::any();
        for &b in &raw {
            kani::assume(b < 0x80);
        }
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        // SAFETY: all bytes in `raw` are < 0x80.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        let _ = parse_hid_fields(s);
    }
}
