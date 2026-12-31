//! The ABI's numbers are unique and decode back, and its lists are the
//! spec's lists.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet, HashSet};

use columen_abi::{
    status, Access, BatchEntry, Error, Fault, MessageInfo, Method, ObjectType, Rights, SlotAddr,
    Trap, MAX_BATCH_ENTRIES, MAX_MESSAGE_WORDS, MAX_TRANSFER_CAPS, NO_INDEX, PAGE_SIZE,
    REGISTER_WORDS,
};

/// Every value has its own number, decodes back to itself, and every
/// other number in the whole range decodes to nothing.
macro_rules! bijective {
    ($ty:ty, $range:expr) => {{
        let mut seen = HashSet::new();
        for v in <$ty>::ALL {
            assert!(seen.insert(v.raw()), "{v:?} shares its number");
            assert_eq!(<$ty>::from_raw(v.raw()), Some(*v));
            assert!(!v.name().is_empty());
        }
        let mut decoded = 0;
        for raw in $range {
            if let Some(v) = <$ty>::from_raw(raw) {
                assert_eq!(v.raw(), raw);
                decoded += 1;
            }
        }
        assert_eq!(decoded, <$ty>::ALL.len());
        let numbers: Vec<_> = <$ty>::ALL.iter().map(|v| v.raw()).collect();
        assert!(
            numbers.windows(2).all(|w| w[0] < w[1]),
            "ALL is not in order"
        );
    }};
}

#[test]
fn every_number_names_one_thing_and_decodes_back() {
    bijective!(Trap, 0..=0xffff_u64);
    bijective!(ObjectType, 0..=u8::MAX);
    bijective!(Method, 0..=u16::MAX);
    bijective!(Access, 0..=u8::MAX);
    bijective!(Error, 0..=u16::MAX);
    bijective!(Fault, 0..=u16::MAX);
    // Beyond the range tried above, nothing is a trap.
    for raw in [0x1_0000, u64::MAX, 1 << 32, (1 << 63) | 3] {
        assert_eq!(Trap::from_raw(raw), None);
    }
    // The kernel's marks in a header are no program's to send: a
    // receiver that sees one knows who wrote it (spec §6.3a, §4.3a).
    for mark in [columen_abi::NOTIFIED, columen_abi::FAULT_REPORT] {
        for with in [0, 1, 0x77, 0x0001_0003] {
            assert_eq!(MessageInfo::from_raw(mark | with), None);
        }
    }
    assert_eq!(columen_abi::NOTIFIED, 1 << 33);
    // 0 is success, so it is never an error.
    assert_eq!(Error::from_raw(0), None);
    assert_eq!(ObjectType::from_raw(0), None);
}

#[test]
fn a_method_number_holds_its_object_type() {
    for m in Method::ALL {
        let [low, high] = m.raw().to_le_bytes();
        assert_eq!(high, m.object().raw(), "{m:?}");
        assert!(low < 32);
    }
    // Within an object the numbers run from 0 without a gap.
    let mut by_object: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    for m in Method::ALL {
        let [low, high] = m.raw().to_le_bytes();
        by_object.entry(high).or_default().push(low);
    }
    for (object, lows) in by_object {
        let expected: Vec<u8> = (0..u8::try_from(lows.len()).unwrap()).collect();
        assert_eq!(lows, expected, "object {object}");
    }
    // Endpoints and notifications have no methods: a Call on an
    // endpoint is a message, and a notification is used by its own
    // traps. (A Reply object is used by its traps too, and answers
    // two questions about its caller.)
    let with_methods: HashSet<_> = Method::ALL.iter().map(|m| m.object()).collect();
    let without: Vec<_> = ObjectType::ALL
        .iter()
        .filter(|t| !with_methods.contains(*t))
        .collect();
    assert_eq!(without, [&ObjectType::Endpoint, &ObjectType::Notification,]);
}

#[test]
fn object_types_split_into_made_and_control() {
    let control: Vec<_> = ObjectType::ALL.iter().filter(|t| t.is_control()).collect();
    assert_eq!(control.len(), 8);
    assert_eq!(ObjectType::ALL.len(), 21);
    // Nothing that stands for hardware or for authority is made from
    // memory alone (review findings C4-1, C14-1). The match has no
    // wildcard: a new object type must be put on one side here.
    for t in ObjectType::ALL {
        let memory_only = match t {
            ObjectType::Untyped
            | ObjectType::Frame
            | ObjectType::AddressSpace
            | ObjectType::Thread
            | ObjectType::SchedContext
            | ObjectType::Endpoint
            | ObjectType::Notification
            | ObjectType::Reply
            | ObjectType::CNode
            | ObjectType::PageTable => true,
            // An interrupt line, an IOMMU context, a group of devices.
            ObjectType::IrqHandler | ObjectType::DmaDomain | ObjectType::Device => false,
            ObjectType::Core
            | ObjectType::Platform
            | ObjectType::Update
            | ObjectType::ExecGrant
            | ObjectType::IommuControl
            | ObjectType::IrqControl
            | ObjectType::IoPorts
            | ObjectType::SchedControl => false,
        };
        assert_eq!(t.retypable(), memory_only, "{t:?}");
        assert!(!(t.is_control() && t.retypable()));
    }
    // From device memory: frames only (design review D-1), nothing the
    // kernel would write its own state into (review finding C15-1).
    let device: Vec<_> = ObjectType::ALL
        .iter()
        .filter(|t| t.from_device_memory())
        .collect();
    assert_eq!(device, [&ObjectType::Frame]);
    assert!(device.iter().all(|t| t.retypable()));
    // Each hardware object has exactly one maker, on a control object.
    // Processor time is not made from memory either: a SchedContext is,
    // and it is empty until the control object fills it.
    assert!(ObjectType::SchedContext.retypable());
    assert!(Method::SchedControlConfigure.object().is_control());
    assert!(Method::ALL
        .iter()
        .filter(|m| m.object() == ObjectType::SchedContext)
        .all(|m| m.name() != "Configure"));
    for (made, maker) in [
        (ObjectType::DmaDomain, Method::IommuControlMakeDomain),
        (ObjectType::IrqHandler, Method::IrqControlIssueHandler),
        (ObjectType::Device, Method::IommuControlIssueDevice),
    ] {
        assert!(!made.retypable() && !made.is_control());
        assert!(maker.object().is_control());
    }
}

#[test]
fn rights_decode_strictly() {
    for raw in 0..=u8::MAX {
        match Rights::from_raw(raw) {
            Some(r) => {
                assert_eq!(r.raw(), raw);
                assert!(Rights::ALL.contains(r));
            }
            None => assert!(raw > 15),
        }
    }
    let all = Rights::READ
        .union(Rights::WRITE)
        .union(Rights::GRANT)
        .union(Rights::REVOKE);
    assert_eq!(all, Rights::ALL);
    assert_eq!(Rights::ALL.intersect(Rights::READ), Rights::READ);
    assert!(!Rights::READ.contains(Rights::WRITE));
    assert!(Rights::NONE.raw() == 0);
}

#[test]
fn a_message_header_decodes_strictly() {
    for label in [0, 1, 0x0100, 0x2400, u16::MAX] {
        for words in 0..=u8::MAX {
            for caps in 0..=u8::MAX {
                let made = MessageInfo::new(label, words, caps);
                assert_eq!(
                    made.is_some(),
                    words <= MAX_MESSAGE_WORDS && caps <= MAX_TRANSFER_CAPS
                );
                if let Some(info) = made {
                    assert_eq!(MessageInfo::from_raw(info.raw()), Some(info));
                    assert_eq!(
                        (info.label(), info.words(), info.caps()),
                        (label, words, caps)
                    );
                    assert_eq!(info.in_registers(), words <= REGISTER_WORDS);
                }
            }
        }
    }
    // Any bit outside the three fields, and any count over its limit,
    // is refused.
    let good = MessageInfo::new(0x0902, 4, 1).unwrap().raw();
    for bit in 0..64 {
        let raw = good ^ (1 << bit);
        if let Some(info) = MessageInfo::from_raw(raw) {
            assert!(bit < 26, "bit {bit} was ignored");
            assert_eq!(info.raw(), raw);
        } else {
            assert!(bit >= 16);
        }
    }
}

#[test]
fn a_status_word_is_success_or_one_error() {
    assert_eq!(status(0), Some(Ok(())));
    for e in Error::ALL {
        assert_eq!(status(u64::from(e.raw())), Some(Err(*e)));
    }
    assert_eq!(status(35), None);
    assert_eq!(status(0x1_0001), None);
    assert_eq!(status(u64::MAX), None);
    let retryable: Vec<_> = Error::ALL.iter().filter(|e| e.retryable()).collect();
    assert_eq!(retryable, [&Error::Busy, &Error::Preempted]);
}

#[test]
fn only_these_traps_block() {
    let blocking: Vec<_> = Trap::ALL.iter().filter(|t| t.blocks()).collect();
    assert_eq!(
        blocking,
        [&Trap::Call, &Trap::ReplyRecv, &Trap::Recv, &Trap::Wait]
    );
}

/// The model and the ABI agree on what can go wrong, by name. The match
/// has no wildcard, so a new error in the model does not compile here
/// until it has an ABI code or a reason not to.
#[test]
fn the_models_errors_have_abi_codes() {
    use columen_model::Error as M;
    let code = |e: M| match e {
        M::InvalidSlot => Some(Error::InvalidSlot),
        M::EmptySlot => Some(Error::EmptySlot),
        M::OccupiedSlot => Some(Error::OccupiedSlot),
        M::WrongKind => Some(Error::WrongKind),
        M::NoRights => Some(Error::NoRights),
        M::NoMemory => Some(Error::NoMemory),
        M::BadArgument => Some(Error::BadArgument),
        M::NotBadgeable => Some(Error::NotBadgeable),
        M::RevokeInProgress => Some(Error::RevokeInProgress),
        M::AlreadyMapped => Some(Error::AlreadyMapped),
        M::NotMapped => Some(Error::NotMapped),
        M::AlreadyBound => Some(Error::AlreadyBound),
        M::Sealed => Some(Error::Sealed),
        M::NotSealed => Some(Error::NotSealed),
        M::MappingConflict => Some(Error::MappingConflict),
        M::TooDeep => Some(Error::TooDeep),
        M::NotConfigured => Some(Error::NotConfigured),
        M::NotEmpty => Some(Error::NotEmpty),
        M::NotAccepted => Some(Error::NotAccepted),
        M::NotReady => Some(Error::NotReady),
        M::TimedOut => Some(Error::TimedOut),
        M::PeerGone => Some(Error::PeerGone),
        M::ReplyUsed => Some(Error::ReplyUsed),
        M::Cancelled => Some(Error::Cancelled),
        M::PathChanged => Some(Error::PathChanged),
        M::NoVector => Some(Error::NoVector),
        // A limit of the model's object table, not of the kernel.
        M::NoObjects => None,
        // Never returned to anyone: the kernel stops instead.
        M::Internal => None,
    };
    for e in [
        M::InvalidSlot,
        M::EmptySlot,
        M::OccupiedSlot,
        M::WrongKind,
        M::NoRights,
        M::NoMemory,
        M::NoObjects,
        M::BadArgument,
        M::NotBadgeable,
        M::RevokeInProgress,
        M::AlreadyMapped,
        M::NotMapped,
        M::AlreadyBound,
        M::Sealed,
        M::NotSealed,
        M::MappingConflict,
        M::TooDeep,
        M::NotConfigured,
        M::NotEmpty,
        M::NotAccepted,
        M::NotReady,
        M::TimedOut,
        M::PeerGone,
        M::ReplyUsed,
        M::Cancelled,
        M::PathChanged,
        M::NoVector,
        M::Internal,
    ] {
        if let Some(abi) = code(e) {
            assert_eq!(format!("{e:?}"), abi.name());
        }
    }
    // The model's rights and access have the ABI's numbers.
    use columen_model::Rights as R;
    assert_eq!(
        [R::READ, R::WRITE, R::GRANT, R::REVOKE, R::ALL].map(R::bits),
        [
            Rights::READ,
            Rights::WRITE,
            Rights::GRANT,
            Rights::REVOKE,
            Rights::ALL
        ]
        .map(Rights::raw)
    );
    for (model, abi) in [
        (columen_model::Access::Read, Access::Read),
        (columen_model::Access::Write, Access::Write),
        (columen_model::Access::Exec, Access::Exec),
    ] {
        assert_eq!(format!("{model:?}"), abi.name());
    }
    assert_eq!(columen_model::FRAME_BITS, columen_abi::MIN_FRAME_BITS);
    assert_eq!(columen_model::MAX_FRAME_BITS, columen_abi::MAX_FRAME_BITS);
    assert_eq!(
        columen_model::MAX_TABLE_LEVELS,
        columen_abi::MAX_TABLE_LEVELS
    );
    assert_eq!(columen_model::HEADER_BITS, columen_abi::OBJECT_HEADER_BITS);
    assert_eq!(1u64 << columen_abi::MIN_FRAME_BITS, PAGE_SIZE);
}

// --- The spec's tables --------------------------------------------------

fn spec() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/spec/atrium-microkernel.md"
    );
    std::fs::read_to_string(path).unwrap()
}

/// The text of a section, from its heading to the next heading.
fn section<'a>(spec: &'a str, heading: &str) -> &'a str {
    let start = spec.find(heading).unwrap_or_else(|| panic!("no {heading}"));
    let rest = &spec[start + heading.len()..];
    let end = rest.find("\n#").unwrap_or(rest.len());
    &rest[..end]
}

/// The rows of the first table in a section, without header and rule.
fn rows(section: &str) -> Vec<Vec<String>> {
    section
        .lines()
        .filter(|l| l.starts_with('|'))
        .skip(2)
        .map(|l| {
            l.trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_string())
                .collect()
        })
        .collect()
}

/// The words in backticks.
fn ticked(cell: &str) -> Vec<String> {
    cell.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[test]
fn the_traps_are_the_specs_traps() {
    let spec = spec();
    let table = rows(section(&spec, "### 4.1 Traps"));
    let listed: Vec<String> = table
        .iter()
        .map(|row| {
            let call = &ticked(&row[0])[0];
            call.split('(').next().unwrap().to_string()
        })
        .collect();
    let ours: Vec<String> = Trap::ALL.iter().map(|t| t.name().to_string()).collect();
    assert_eq!(listed, ours);
    for (row, trap) in table.iter().zip(Trap::ALL) {
        assert_eq!(row[2] != "no", trap.blocks(), "{trap:?}");
    }
}

#[test]
fn the_methods_are_the_specs_methods() {
    let spec = spec();
    let table = rows(section(&spec, "### 4.2 Methods"));
    let mut listed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in &table {
        // A method is a capitalised word in backticks; arguments and
        // other objects' names appear in backticks inside parentheses
        // only, which are dropped first.
        let mut cell = String::new();
        let mut depth = 0;
        for ch in row[1].chars() {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ if depth == 0 => cell.push(ch),
                _ => {}
            }
        }
        assert!(listed.insert(row[0].clone(), ticked(&cell)).is_none());
    }
    let mut ours: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in Method::ALL {
        ours.entry(m.object().name().to_string())
            .or_default()
            .push(m.name().to_string());
    }
    assert_eq!(listed, ours);
    // And the count the spec states.
    let total: usize = ours.values().map(Vec::len).sum();
    assert_eq!(total, Method::ALL.len());
    assert!(spec.contains(&format!("7 traps and {total} methods")));
}

#[test]
fn the_object_types_are_the_specs_object_types() {
    let spec = spec();
    let table = rows(section(&spec, "### 3.2 Object types"));
    let mut listed = Vec::new();
    for row in &table {
        let name = row[0].trim_matches('*').to_string();
        if name == "Control objects" {
            listed.extend(ticked(&row[1]));
        } else {
            listed.push(name);
        }
    }
    let ours: Vec<String> = ObjectType::ALL
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    let (a, b): (BTreeSet<_>, BTreeSet<_>) = (
        listed.iter().cloned().collect(),
        ours.iter().cloned().collect(),
    );
    assert_eq!(a, b);
    assert_eq!(listed.len(), ours.len());
}

#[test]
fn the_faults_are_the_specs_faults() {
    let spec = spec();
    let listed: Vec<String> = rows(section(&spec, "### 4.3 Faults are messages"))
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    let ours: Vec<String> = Fault::ALL.iter().map(|f| f.name().to_string()).collect();
    let (a, b): (BTreeSet<_>, BTreeSet<_>) = (
        listed.iter().cloned().collect(),
        ours.iter().cloned().collect(),
    );
    assert_eq!(a, b);
    assert_eq!(listed.len(), ours.len());
}

/// The prose, not only the tables: in the sections that define objects,
/// calls, kernel entry and IPC, every capitalised word in backticks is
/// something this crate defines, or is on the short list of other things
/// the text mentions. A method named in a sentence but missing from the
/// table (review finding C14-2) fails here.
#[test]
fn the_specs_prose_names_only_what_exists() {
    let spec = spec();
    let start = spec.find("## 3. Objects and capabilities").unwrap();
    let end = spec.find("## 7. Devices").unwrap();
    let mut known: HashSet<String> = HashSet::new();
    for t in Trap::ALL {
        known.insert(t.name().into());
    }
    for t in ObjectType::ALL {
        known.insert(t.name().into());
    }
    for e in Error::ALL {
        known.insert(e.name().into());
    }
    for m in Method::ALL {
        known.insert(m.name().into());
        known.insert(format!("{}.{}", m.object().name(), m.name()));
    }
    // The crate's own types, and the flag of a status word.
    let _: u64 = columen_abi::REPLIED | columen_abi::CAPS_KEPT | columen_abi::ANSWER_LOST;
    let _ = columen_abi::Transfer::Give;
    for item in [
        "SlotAddr",
        "BatchEntry",
        "MessageInfo",
        "REPLIED",
        "CAPS_KEPT",
        "ANSWER_LOST",
        "Transfer",
    ] {
        known.insert(item.into());
    }
    // Not ABI items: CPU instructions, a state of a frame, and names of
    // things the text says do not exist.
    for other in [
        "SVC",
        "SYSCALL",
        "IRET",
        "UMWAIT",
        "INVLPG",
        "INVPCID",
        "TLBI",
        "WFE",
        "WFET",
        "AWAIT.USER",
        "AWAIT.L1",
        "E0PD",
        "Sealed",
        "CallAsync",
    ] {
        known.insert(other.into());
    }
    let mut unknown = BTreeSet::new();
    for word in ticked(&spec[start..end]) {
        let shaped = word.split('.').all(|part| {
            part.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && part.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if shaped && !known.contains(&word) {
            unknown.insert(word);
        }
    }
    assert!(unknown.is_empty(), "the spec names {unknown:?}");
}

#[test]
fn a_slot_address_is_one_word_and_every_word_is_one() {
    let samples = [0, 1, 7, 0x1234_5678, NO_INDEX - 1, NO_INDEX];
    for index in samples {
        let root = SlotAddr::root(index);
        assert_eq!((root.cnode(), root.index()), (None, index));
        assert_eq!(SlotAddr::from_raw(root.raw()), root);
        for cnode in samples {
            match SlotAddr::within(cnode, index) {
                Some(a) => {
                    assert_eq!((a.cnode(), a.index()), (Some(cnode), index));
                    assert_eq!(SlotAddr::from_raw(a.raw()), a);
                    assert_ne!(a.raw(), root.raw());
                }
                None => assert_eq!(cnode, NO_INDEX),
            }
        }
    }
    for raw in [0, 1, u64::MAX, 0xffff_ffff_0000_0003, 0x0000_0002_0000_0003] {
        assert_eq!(SlotAddr::from_raw(raw).raw(), raw);
    }
    assert_eq!(SlotAddr::from_raw(0xffff_ffff_0000_0003), SlotAddr::root(3));
    assert_eq!(
        Some(SlotAddr::from_raw(0x0000_0002_0000_0003)),
        SlotAddr::within(2, 3)
    );
}

#[test]
fn a_batch_entry_is_two_words_and_decodes_strictly() {
    let addresses = [0, PAGE_SIZE, 0x7fff_ffff_f000, !(PAGE_SIZE - 1)];
    let mut made = 0;
    for frame in [0, 5, NO_INDEX] {
        for grant in [None, Some(0), Some(9), Some(NO_INDEX)] {
            for address in addresses.into_iter().chain([1, PAGE_SIZE + 8, 4095]) {
                for access in Access::ALL {
                    let entry = BatchEntry::new(frame, grant, address, *access);
                    let fits = address % PAGE_SIZE == 0
                        && grant != Some(NO_INDEX)
                        && grant.is_some() == (*access == Access::Exec);
                    assert_eq!(entry.is_some(), fits);
                    if let Some(e) = entry {
                        made += 1;
                        assert_eq!(BatchEntry::from_raw(e.raw()), Some(e));
                        assert_eq!(
                            (e.frame(), e.grant(), e.address(), e.access()),
                            (frame, grant, address, *access)
                        );
                    }
                }
            }
        }
    }
    assert_eq!(made, 48);
    // Every bit of the two words is either used or must be zero.
    let good = BatchEntry::new(5, Some(9), 0x4000, Access::Exec)
        .unwrap()
        .raw();
    for word in 0..2 {
        for bit in 0..64 {
            let mut raw = good;
            raw[word] ^= 1 << bit;
            match BatchEntry::from_raw(raw) {
                Some(e) => assert_eq!(e.raw(), raw, "word {word} bit {bit} was ignored"),
                None => assert!(word == 1 && bit < 12 || word == 0, "word {word} bit {bit}"),
            }
        }
    }
    // Access 3 names nothing; a grant without exec, and exec without one.
    assert_eq!(BatchEntry::from_raw([good[0], 0x4000 | 3]), None);
    assert_eq!(BatchEntry::from_raw([good[0], 0x4000]), None);
    let no_grant = (u64::from(NO_INDEX) << 32) | 5;
    assert_eq!(BatchEntry::from_raw([no_grant, 0x4000 | 2]), None);
    assert!(BatchEntry::from_raw([no_grant, 0x4000 | 1]).is_some());
    assert_eq!(MAX_BATCH_ENTRIES, 119);
}

/// Kernel spec §5.5, review findings C25-1 and C26-1: a call that takes
/// something away is never answered "busy". Three versions of the rule
/// said otherwise, so the wording is pinned: no sentence of §5.5 has a
/// removing call returning `Busy`, and the rule itself is there.
#[test]
fn the_spec_never_has_a_removing_call_return_busy() {
    let spec = spec();
    let text = section(&spec, "### 5.5 ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // The same four callers as the text of `Error::Busy`.
    assert_eq!(
        text.matches("Only `Seal`, `Map`, `MapTable` and `Retype`")
            .count(),
        2
    );
    let abi = include_str!("../src/lib.rs");
    let busy = &abi[..abi.find("Busy = 16").unwrap()];
    let busy = &busy[busy.rfind("TooDeep = 15").unwrap()..];
    for caller in ["`Seal`", "`Map`", "`MapTable`", "`Retype`"] {
        assert!(busy.contains(caller), "Error::Busy does not name {caller}");
    }
    assert!(text.contains("None of these is ever refused or put off because of a record."));
    let removing = [
        "Unmap`",
        "`Delete`",
        "`Revoke`",
        "Deletion",
        "deletion",
        "revocation",
    ];
    for sentence in text.split(". ") {
        let Some(at) = removing.iter().filter_map(|r| sentence.find(r)).min() else {
            continue;
        };
        let rest = &sentence[at..];
        for verb in ["return `Busy`", "returns `Busy`", "returned `Busy`"] {
            assert!(
                !rest.contains(verb),
                "§5.5 has a removing call return Busy: {sentence}"
            );
        }
    }
}

/// Index 0 of every CNode is the kernel's park slot (review findings
/// C50-5 and C51-1). The model cannot check that the kernel refuses it,
/// since the model keeps that slot elsewhere, so the paths that must
/// refuse it are listed in the spec, and the list is pinned here for
/// the kernel's own tests to follow.
#[test]
fn the_spec_lists_every_path_that_refuses_the_park_slot() {
    assert_eq!(columen_abi::PARK_INDEX, 0);
    let spec = spec();
    let text = section(&spec, "### 3.3 ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let at = text
        .find("Every path that takes a slot index refuses index 0")
        .unwrap();
    let rule = &text[at..];
    let rule = &rule[..rule.find("Modelled in").unwrap()];
    for path in [
        "the first lookup",
        "the second lookup",
        "the restart of a preempted `Delete` or `Revoke`",
        "the slots named to receive capabilities",
        "the destinations of `Retype`",
        "the CNode given to `SetRoot`",
    ] {
        assert!(rule.contains(path), "not listed: {path}");
    }
    assert!(rule.contains("`InvalidSlot`"));
    // And both sides say how the model's indices map.
    assert!(text.contains("a model index is the kernel's index minus one"));
    let abi = include_str!("../src/lib.rs");
    assert!(abi.contains("kernel index = model index + 1"));
    let boot = section(&spec, "### 3.2 ");
    assert!(boot.contains("start at index 1"));
}

#[test]
fn on_x86_64_every_register_has_one_job_and_syscall_destroys_no_argument() {
    use columen_abi::x86_64::{
        Register, CAPABILITY, INFO, KEPT, LOST, SECOND, TIMEOUT, TRAP, WORDS,
    };
    // The two timeouts that are no count: nought only asks, all ones
    // never comes. A register left at nought polls.
    assert_eq!((columen_abi::NO_WAIT, columen_abi::FOREVER), (0, u64::MAX));
    assert_eq!(columen_abi::ENDLESS, u64::MAX);
    assert_eq!(TIMEOUT, Register::R10);
    let mut carries = vec![TRAP, CAPABILITY, INFO, SECOND, TIMEOUT];
    carries.extend(WORDS);
    assert_eq!(WORDS.len(), usize::from(columen_abi::REGISTER_WORDS));
    // What the processor itself overwrites at SYSCALL: the return
    // address goes to rcx and the flags to r11 (written here a second
    // time, from the processor manual and not from the crate).
    for lost in [Register::Rcx, Register::R11] {
        assert!(LOST.contains(&lost));
        assert!(
            !carries.contains(&lost),
            "{} carries something",
            lost.name()
        );
    }
    assert!(!carries.contains(&Register::Rsp));
    // Each of the sixteen is in exactly one list.
    for r in Register::ALL {
        let times = carries.iter().filter(|c| *c == r).count()
            + LOST.iter().filter(|c| *c == r).count()
            + KEPT.iter().filter(|c| *c == r).count();
        assert_eq!(times, 1, "{}", r.name());
    }
    assert_eq!(Register::ALL.len(), 16);
    // The spec says the same, register by register.
    let spec = spec();
    let entry = section(&spec, "### 5.2 Entry");
    let named = |r: &Register| format!("`{}`", r.name());
    let words: Vec<String> = WORDS.iter().map(named).collect();
    for sentence in [
        format!("trap number in {}", named(&TRAP)),
        format!("capability in {}", named(&CAPABILITY)),
        format!("message header in {}", named(&INFO)),
        format!("second capability in {}", named(&SECOND)),
        format!("timeout in {}", named(&TIMEOUT)),
        format!("message words in {}", words.join(", ")),
        format!("status in {}", named(&TRAP)),
        format!("badge in {}", named(&CAPABILITY)),
        format!("{} and {} carry nothing", named(&LOST[0]), named(&LOST[1])),
        format!(
            "{}, {}, {} are left as they were",
            named(&KEPT[0]),
            named(&KEPT[1]),
            named(&KEPT[2])
        ),
    ] {
        let flat = entry.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(&sentence),
            "the spec does not say: {sentence}"
        );
    }
}

#[test]
fn on_arm64_every_register_has_one_job_and_the_image_has_a_place_for_each_word() {
    use columen_abi::aarch64::{
        Register, CAPABILITY, CAUSE, ERROR_MASK, FAULT, INFO, INSTRUCTION_WORD, KEPT_FROM,
        OUTSIDE_ERROR, REGISTER_IMAGE, SAY, SECOND, STACK_WORD, STATE_WORD, THREAD_WORD, TIMEOUT,
        TRAP, TRAP_PAGE_CODE, TRAP_PAGE_FILL, WORDS,
    };
    let mut carries = vec![TRAP, CAPABILITY, INFO, SECOND, TIMEOUT];
    carries.extend(WORDS);
    // Each of `x0` to `x30` carries one thing or is kept.
    assert_eq!(Register::ALL.len(), 31);
    for (n, r) in Register::ALL.iter().enumerate() {
        assert_eq!((usize::from(r.raw()), r.name()), (n, &*format!("x{n}")));
        let times = carries.iter().filter(|c| *c == r).count();
        let kept = usize::from(r.raw() >= KEPT_FROM.raw());
        assert_eq!(times + kept, 1, "{}", r.name());
    }
    for (n, r) in SAY.iter().enumerate() {
        assert!(!SAY[..n].contains(r) && ![TRAP, CAPABILITY].contains(r));
    }
    assert!(FAULT.iter().all(|r| carries.contains(r)));
    // The image: the general registers and four words after them.
    let after = [STACK_WORD, INSTRUCTION_WORD, STATE_WORD, THREAD_WORD];
    assert_eq!(after, [31, 32, 33, 34]);
    assert_eq!(usize::from(REGISTER_IMAGE), 35);
    // The instructions as the architecture encodes them: `SVC #0`,
    // `RET` (through `x30`), `BRK #0`.
    let word = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    assert_eq!(word(&TRAP_PAGE_CODE[..4]), 0b11010100_000 << 21 | 0b00001);
    assert_eq!(word(&TRAP_PAGE_CODE[4..]), 0xd65f_0000 | 30 << 5);
    assert_eq!(word(&TRAP_PAGE_FILL), 0b11010100_001 << 21);
    // No class makes a cause that says a trap, and what is said of an
    // address outside fits where the processor's words do.
    assert!((0..64u64).all(|class| CAUSE | class != 0 && CAUSE & class == 0));
    assert_eq!(OUTSIDE_ERROR & !ERROR_MASK, 0);
    let spec = spec();
    let flat = section(&spec, "### 5.2 Entry")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let named = |r: &Register| format!("`{}`", r.name());
    let words: Vec<String> = WORDS.iter().map(named).collect();
    for sentence in [
        format!("trap number in {}", named(&TRAP)),
        format!("capability in {}", named(&CAPABILITY)),
        format!("message header in {}", named(&INFO)),
        format!("second capability in {}", named(&SECOND)),
        format!("timeout in {}", named(&TIMEOUT)),
        format!("message words in {}", words.join(", ")),
        format!("status in {}", named(&TRAP)),
        format!("badge in {}", named(&CAPABILITY)),
        format!("from {} on are left as they were", named(&KEPT_FROM)),
    ] {
        assert!(
            flat.contains(&sentence),
            "the spec does not say: {sentence}"
        );
    }
}

#[test]
fn every_method_has_a_row_of_arguments_and_the_spec_has_the_same() {
    use columen_abi::arguments::{layout, Reach, Word, LAYOUTS};
    // A row for every method, in the methods' order.
    let listed: Vec<Method> = LAYOUTS.iter().map(|l| l.method).collect();
    assert_eq!(listed, Method::ALL);
    for l in LAYOUTS {
        assert_eq!(layout(l.method), Some(l));
        let Some(words) = l.words else {
            assert!(!l.takes(0) && l.word(0).is_none());
            continue;
        };
        // A list is the last word, and the counts follow from it.
        let fixed = u8::try_from(words.len()).unwrap();
        for (i, word) in words.iter().enumerate() {
            assert_eq!(l.word(i), Some(*word));
            assert_eq!(
                matches!(word, Word::Slots(_)),
                i + 1 == words.len() && matches!(words.last(), Some(Word::Slots(_))),
                "{:?}",
                l.method
            );
        }
        let list = matches!(words.last(), Some(Word::Slots(_)));
        assert!(l.takes(fixed));
        assert_eq!(l.takes(fixed + 1), list, "{:?}", l.method);
        assert_eq!(l.word(words.len()).is_some(), list);
        if fixed > 0 {
            assert!(!l.takes(fixed - 1), "{:?}", l.method);
        }
    }
    // The spec's table says the same, word for word.
    let spec = spec();
    let table = rows(section(&spec, "### 4.2a Where a method's arguments are"));
    assert_eq!(table.len(), LAYOUTS.len());
    for (row, l) in table.iter().zip(LAYOUTS) {
        let name = format!("{}.{}", l.method.object().name(), l.method.name());
        assert_eq!(ticked(&row[0]), std::slice::from_ref(&name));
        match l.words {
            None => {
                assert_eq!(row[1], "", "{name}");
                assert_eq!(row[2], "not laid out yet", "{name}");
            }
            Some(words) => {
                assert_eq!(ticked(&row[1]), [l.on.name()], "{name}");
                let ours: Vec<&str> = words.iter().map(|w| w.name()).collect();
                assert_eq!(ticked(&row[2]), ours, "{name}");
                assert_eq!(row[2] == "none", words.is_empty(), "{name}");
            }
        }
    }
    // The rights of a reach are the spec's sentence.
    for (reach, rights) in [
        (Reach::Use, Rights::READ),
        (Reach::Place, Rights::WRITE),
        (Reach::Remove, Rights::WRITE),
        (Reach::Own, Rights::READ.union(Rights::REVOKE)),
        (Reach::Revoke, Rights::READ.union(Rights::WRITE)),
        (Reach::Take, Rights::READ.union(Rights::WRITE)),
    ] {
        assert_eq!(reach.needs(), rights);
    }
    assert_eq!(Reach::ALL.len(), 6);
}
