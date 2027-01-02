//! Every call the runtime writes, held against the ABI
//! (`columen_abi::arguments`, `columen_abi::x86_64`) through a gate
//! that records what it was given.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    missing_docs
)]

use columen_abi::arguments::{self, NO_SLOT};
use columen_abi::ports::Width;
use columen_abi::{
    Access, Error as Refusal, MessageInfo, Method, ObjectType, Rights, SlotAddr, Taking, Transfer,
    Trap, ANSWER_LOST, CAPS_KEPT, FAULT_REPORT, FOREVER, NOTIFIED, REPLIED,
};
use columen_rt::arch::own::IMAGE;
use columen_rt::buffer::{Buffer, WORDS};
use columen_rt::cap::{self, Arg, Cap, Handler, Kernel, Ticket, OFFERED};
use columen_rt::ipc::{self, HandedOver, Heard, Message, Nobody};
use columen_rt::memory::Untypeds;
use columen_rt::slots::Slots;
use columen_rt::{again, retype_tries, Error, Gate, Registers};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};

/// A gate that keeps every trap made and answers each with the next
/// of the answers it was given (all noughts when it has none left).
#[derive(Default)]
struct Recorder {
    made: RefCell<Vec<Registers>>,
    answers: RefCell<Vec<Registers>>,
}

impl Gate for Recorder {
    fn enter(&self, r: &mut Registers) {
        self.made.borrow_mut().push(*r);
        let mut answers = self.answers.borrow_mut();
        *r = if answers.is_empty() {
            Registers {
                trap: 0,
                capability: 0,
                // One word: what a method that answers with a word
                // answers with.
                info: MessageInfo::new(0, 1, 0).unwrap().raw(),
                second: 0,
                timeout: 0,
                words: [0; 6],
            }
        } else {
            answers.remove(0)
        };
    }
}

impl Recorder {
    fn answering(answers: Vec<Registers>) -> Recorder {
        Recorder {
            made: RefCell::default(),
            answers: RefCell::new(answers),
        }
    }
    fn last(&self) -> Registers {
        *self.made.borrow().last().expect("a trap was made")
    }
    fn count(&self) -> usize {
        self.made.borrow().len()
    }
}

fn answer(trap: u64, capability: u64, info: u64, words: [u64; 6]) -> Registers {
    Registers {
        trap,
        capability,
        info,
        second: 0,
        timeout: 0,
        words,
    }
}

fn fresh() -> Box<[AtomicU64; WORDS]> {
    Box::new(std::array::from_fn(|_| AtomicU64::new(0)))
}

fn s(n: u32) -> SlotAddr {
    SlotAddr::within(7, n).unwrap()
}

#[test]
fn the_methods_offered_are_those_the_table_lays_out() {
    let laid: Vec<Method> = arguments::LAYOUTS
        .iter()
        .filter(|l| l.words.is_some())
        .map(|l| l.method)
        .collect();
    assert!(laid.len() > 30);
    for m in &laid {
        assert!(
            OFFERED.contains(m),
            "{} has a row and is not offered",
            m.name()
        );
    }
    for m in OFFERED {
        assert!(laid.contains(m), "{} is offered and has no row", m.name());
    }
    assert_eq!(laid.len(), OFFERED.len());
}

/// Each wrapper is made once; what the gate was given must be a
/// `Call` on the capability, with the method as its label, and words
/// that are slots, indices, numbers and rights where the table says.
#[test]
fn every_wrapper_writes_what_the_table_says() {
    let gate = Recorder::default();
    let words = fresh();
    let k = Kernel::new(&gate).with(Buffer::over(&words));
    let on = s(1);
    let seen: RefCell<Vec<Method>> = RefCell::default();
    let check = |gate: &Recorder, method: Method, want: &[u64]| {
        let r = gate.last();
        assert_eq!(r.trap, Trap::Call.raw(), "{}", method.name());
        assert_eq!(r.capability, on.raw(), "{}", method.name());
        let info = MessageInfo::from_raw(r.info).expect("a header");
        assert_eq!(info.label(), method.raw(), "{}", method.name());
        assert_eq!(usize::from(info.words()), want.len(), "{}", method.name());
        assert_eq!(info.caps(), 0);
        let layout = arguments::layout(method).unwrap();
        assert!(layout.takes(info.words()), "{}", method.name());
        for (n, word) in want.iter().enumerate() {
            let got = if n < 6 {
                r.words[n]
            } else {
                words[n - 6].load(Ordering::Relaxed)
            };
            assert_eq!(got, *word, "{} word {n}", method.name());
        }
        seen.borrow_mut().push(method);
    };
    let u: Cap<cap::Untyped> = Cap::at(on);
    u.retype(&k, ObjectType::Frame, 12, &[s(2), s(3)]).unwrap();
    check(
        &gate,
        Method::UntypedRetype,
        &[2, 12, s(2).raw(), s(3).raw()],
    );
    // More objects than registers carry: the rest through the buffer.
    u.retype(
        &k,
        ObjectType::Endpoint,
        0,
        &[s(2), s(3), s(4), s(5), s(6), s(8)],
    )
    .unwrap();
    check(
        &gate,
        Method::UntypedRetype,
        &[
            6,
            0,
            s(2).raw(),
            s(3).raw(),
            s(4).raw(),
            s(5).raw(),
            s(6).raw(),
            s(8).raw(),
        ],
    );
    seen.borrow_mut().pop();

    let f: Cap<cap::Frame> = Cap::at(on);
    f.map(&k, Cap::at(s(2)), 0x7000, Access::Write, None)
        .unwrap();
    check(&gate, Method::FrameMap, &[s(2).raw(), 0x7001, NO_SLOT]);
    f.map(
        &k,
        Cap::at(s(2)),
        0x7000,
        Access::Exec,
        Some(Ticket::bound(Cap::at(s(9)))),
    )
    .unwrap();
    check(&gate, Method::FrameMap, &[s(2).raw(), 0x7002, s(9).raw()]);
    seen.borrow_mut().pop();
    f.unmap(&k).unwrap();
    check(&gate, Method::FrameUnmap, &[]);
    f.seal(&k).unwrap();
    check(&gate, Method::FrameSeal, &[]);

    let a: Cap<cap::Space> = Cap::at(on);
    a.set_trap_page(&k, Cap::at(s(2)), None).unwrap();
    check(
        &gate,
        Method::AddressSpaceSetTrapPage,
        &[s(2).raw(), u64::MAX],
    );
    a.map_table(&k, Cap::at(s(2)), 0x4000_0000, 3).unwrap();
    check(
        &gate,
        Method::AddressSpaceMapTable,
        &[s(2).raw(), 0x4000_0000, 3],
    );
    let p: Cap<cap::PageTable> = Cap::at(on);
    p.unmap(&k).unwrap();
    check(&gate, Method::PageTableUnmap, &[]);

    let t: Cap<cap::Thread> = Cap::at(on);
    t.set_space(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::ThreadSetSpace, &[s(2).raw()]);
    t.set_root(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::ThreadSetRoot, &[s(2).raw()]);
    t.set_buffer(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::ThreadSetIpcBuffer, &[s(2).raw()]);
    t.set_fault_endpoint(&k, Some(Cap::at(s(2)))).unwrap();
    check(&gate, Method::ThreadSetFaultEndpoint, &[s(2).raw()]);
    t.set_fault_endpoint(&k, None).unwrap();
    check(&gate, Method::ThreadSetFaultEndpoint, &[NO_SLOT]);
    seen.borrow_mut().pop();
    t.bind_sched(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::ThreadBindSchedContext, &[s(2).raw()]);
    t.set_reserve(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::ThreadSetReserve, &[s(2).raw()]);
    t.set_priority(&k, 9, Cap::at(s(2))).unwrap();
    check(&gate, Method::ThreadSetPriority, &[9, s(2).raw()]);
    t.bind_notification(&k, Some(Cap::at(s(2)))).unwrap();
    check(&gate, Method::ThreadBindNotification, &[s(2).raw()]);
    t.bind_notification(&k, None).unwrap();
    check(&gate, Method::ThreadBindNotification, &[NO_SLOT]);
    seen.borrow_mut().pop();
    t.resume(&k).unwrap();
    check(&gate, Method::ThreadResume, &[]);
    t.suspend(&k).unwrap();
    check(&gate, Method::ThreadSuspend, &[]);
    t.read_registers(&k).unwrap();
    check(&gate, Method::ThreadReadRegisters, &[]);
    let image: [u64; IMAGE] = std::array::from_fn(|n| 0x100 + n as u64);
    t.write_registers(&k, &image).unwrap();
    check(&gate, Method::ThreadWriteRegisters, &[]);
    for (n, word) in image.iter().enumerate() {
        assert_eq!(words[n].load(Ordering::Relaxed), *word);
    }
    words[0].store(3, Ordering::Relaxed);
    words[1].store(1, Ordering::Relaxed);
    words[2].store(7, Ordering::Relaxed);
    words[3].store(8, Ordering::Relaxed);
    let faults = |heard| cap::Faults {
        count: 3,
        heard,
        called_by: 7,
        works_for: 8,
        answered: true,
    };
    words[4].store(1, Ordering::Relaxed);
    assert_eq!(t.read_faults(&k), Ok(faults(true)));
    words[1].store(0, Ordering::Relaxed);
    assert_eq!(t.read_faults(&k), Ok(faults(false)));
    words[1].store(2, Ordering::Relaxed);
    assert_eq!(t.read_faults(&k), Err(Error::BadAnswer(2)));
    check(&gate, Method::ThreadReadFaults, &[]);

    let sc: Cap<cap::Sched> = Cap::at(on);
    words[2].store(9, Ordering::Relaxed);
    words[3].store(4, Ordering::Relaxed);
    words[4].store(columen_abi::pair::SECOND, Ordering::Relaxed);
    let consumed = cap::Consumed {
        ran: 3,
        left: 2,
        emptied: 9,
        forgiven: 4,
        pair: Some(cap::Place::Second),
    };
    assert_eq!(sc.consumed(&k), Ok(consumed));
    let less = cap::Consumed {
        ran: consumed.ran - 1,
        ..consumed
    };
    assert_eq!((consumed.since(less), less.since(consumed)), (1, 0));
    for (word, pair) in [
        (columen_abi::pair::NONE, Ok(None)),
        (columen_abi::pair::FIRST, Ok(Some(cap::Place::First))),
        (3, Err(Error::BadAnswer(3))),
    ] {
        words[4].store(word, Ordering::Relaxed);
        assert_eq!(sc.consumed(&k).map(|c| c.pair), pair);
    }
    check(&gate, Method::SchedContextConsumed, &[]);
    sc.unbind(&k).unwrap();
    check(&gate, Method::SchedContextUnbind, &[]);
    let ctl: Cap<cap::SchedControl> = Cap::at(on);
    ctl.configure(&k, Cap::at(s(2)), 1000, 5000, 2).unwrap();
    check(
        &gate,
        Method::SchedControlConfigure,
        &[s(2).raw(), 1000, 5000, 2],
    );
    ctl.set_priority(&k, Cap::at(s(2)), 7, 40).unwrap();
    check(&gate, Method::SchedControlSetPriority, &[s(2).raw(), 7, 40]);
    ctl.set_second(&k, Cap::at(s(2)), Some(Cap::at(s(3))))
        .unwrap();
    check(
        &gate,
        Method::SchedControlSetSecond,
        &[s(2).raw(), s(3).raw()],
    );
    ctl.set_number(&k, Cap::at(s(2)), 0x77).unwrap();
    check(&gate, Method::SchedControlSetNumber, &[s(2).raw(), 0x77]);
    ctl.interrupt_time(&k, 2).unwrap();
    check(&gate, Method::SchedControlInterruptTime, &[2]);

    let rep: Cap<cap::Reply> = Cap::at(on);
    rep.meeting(&k).unwrap();
    check(&gate, Method::ReplyMeeting, &[]);
    rep.lost(&k).unwrap();
    check(&gate, Method::ReplyLost, &[]);

    let c: Cap<cap::CNode> = Cap::at(on);
    c.copy(&k, s(2), 40, Rights::READ).unwrap();
    check(&gate, Method::CNodeCopy, &[s(2).raw(), 40, 1]);
    c.copy_owner(&k, s(2), 41, Rights::ALL).unwrap();
    check(&gate, Method::CNodeCopyOwner, &[s(2).raw(), 41, 15]);
    c.mint(&k, s(2), 42, Rights::WRITE, 0xbad9e).unwrap();
    check(&gate, Method::CNodeMint, &[s(2).raw(), 42, 2, 0xbad9e]);
    c.move_in(&k, s(2), 43).unwrap();
    check(&gate, Method::CNodeMove, &[s(2).raw(), 43]);
    c.delete(&k, 44).unwrap();
    check(&gate, Method::CNodeDelete, &[44]);
    c.revoke(&k, 45).unwrap();
    check(&gate, Method::CNodeRevoke, &[45]);

    let x: Cap<cap::ExecGrant> = Cap::at(on);
    assert_eq!(x.bind(&k, Cap::at(s(2)), s(3)).unwrap().slot(), s(3));
    check(&gate, Method::ExecGrantBind, &[s(2).raw(), s(3).raw()]);
    x.endorse(&k, Cap::at(s(2)), s(3)).unwrap();
    check(&gate, Method::ExecGrantEndorse, &[s(2).raw(), s(3).raw()]);

    let io: Cap<cap::IommuControl> = Cap::at(on);
    io.make_domain(&k, Cap::at(s(2)), s(3)).unwrap();
    check(
        &gate,
        Method::IommuControlMakeDomain,
        &[s(2).raw(), s(3).raw()],
    );
    io.issue_device(&k, 9, s(3)).unwrap();
    check(&gate, Method::IommuControlIssueDevice, &[9, s(3).raw()]);
    let d: Cap<cap::DmaDomain> = Cap::at(on);
    d.attach(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::DmaDomainAttach, &[s(2).raw()]);
    d.detach(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::DmaDomainDetach, &[s(2).raw()]);
    d.map_table(&k, Cap::at(s(2)), 0x20_0000, 4).unwrap();
    check(
        &gate,
        Method::DmaDomainMapTable,
        &[s(2).raw(), 0x20_0000, 4],
    );

    let irq: Cap<cap::IrqControl> = Cap::at(on);
    let what = Handler {
        memory: Cap::at(s(2)),
        device: Cap::at(s(3)),
        first: 4,
        count: 5,
        core: 1,
    };
    irq.issue_handler(&k, what, s(8)).unwrap();
    check(
        &gate,
        Method::IrqControlIssueHandler,
        &[s(2).raw(), s(3).raw(), 4, 5, 1, s(8).raw()],
    );
    let p: Cap<cap::IoPorts> = Cap::at(on);
    p.read(&k, 0x3ff, Width::One).unwrap();
    check(&gate, Method::IoPortsRead, &[0x3ff, 1]);
    p.write(&k, 0x3fc, Width::Four, 0xffff_fffe).unwrap();
    check(&gate, Method::IoPortsWrite, &[0x3fc, 4, 0xffff_fffe]);
    let d: Cap<cap::Device> = Cap::at(on);
    d.refused(&k).unwrap();
    check(&gate, Method::DeviceRefused, &[]);
    d.refused_address(&k).unwrap();
    check(&gate, Method::DeviceRefusedAddress, &[]);
    let h: Cap<cap::IrqHandler> = Cap::at(on);
    h.set_notification(&k, Cap::at(s(2))).unwrap();
    check(&gate, Method::IrqHandlerSetNotification, &[s(2).raw()]);
    h.ack(&k).unwrap();
    check(&gate, Method::IrqHandlerAck, &[]);

    // Every method offered was made by its wrapper, once.
    let mut want: Vec<u16> = OFFERED.iter().map(|m| m.raw()).collect();
    let mut got: Vec<u16> = seen.borrow().iter().map(|m| m.raw()).collect();
    want.sort_unstable();
    got.sort_unstable();
    assert_eq!(got, want);
}

/// Arguments that are not what the table says are refused before any
/// trap: a word of the wrong kind, a word too many, a word too few,
/// and a method with no row.
#[test]
fn a_call_the_table_does_not_describe_is_not_sent() {
    let gate = Recorder::default();
    let on = s(1);
    let bad: &[(Method, &[Arg])] = &[
        (Method::ThreadSetSpace, &[Arg::Value(3)]),
        (Method::ThreadSetSpace, &[Arg::Index(3)]),
        (Method::ThreadSetSpace, &[]),
        (Method::ThreadSetSpace, &[Arg::Slot(s(2)), Arg::Slot(s(3))]),
        (Method::CNodeDelete, &[Arg::Slot(s(2))]),
        (
            Method::CNodeCopy,
            &[Arg::Slot(s(2)), Arg::Index(4), Arg::Value(1)],
        ),
        (
            Method::FrameMap,
            &[Arg::Slot(s(2)), Arg::Value(0), Arg::Slot(s(3))],
        ),
        (Method::UntypedRetype, &[Arg::Value(2), Arg::Value(12)]),
        (
            Method::UntypedRetype,
            &[Arg::Value(2), Arg::Value(12), Arg::Value(1)],
        ),
        (Method::AddressSpaceMapBatch, &[]),
        (Method::ThreadConfigure, &[]),
    ];
    for (method, args) in bad {
        assert_eq!(
            cap::invoke(&gate, None, on, *method, args),
            Err(Error::Layout(*method)),
            "{} {args:?}",
            method.name()
        );
    }
    assert_eq!(gate.count(), 0);
    // And the control: the same door lets a good call through.
    cap::invoke(&gate, None, on, Method::ThreadSetSpace, &[Arg::Slot(s(2))]).unwrap();
    assert_eq!(gate.count(), 1);
}

#[test]
fn words_beyond_the_registers_need_the_buffer() {
    let gate = Recorder::default();
    let k = Kernel::new(&gate);
    let u: Cap<cap::Untyped> = Cap::at(s(1));
    let five = [s(2), s(3), s(4), s(5), s(6)];
    assert_eq!(
        u.retype(&k, ObjectType::Frame, 12, &five),
        Err(Error::NoBuffer)
    );
    assert_eq!(gate.count(), 0);
    u.retype(&k, ObjectType::Frame, 12, &five[..4]).unwrap();
    assert_eq!(gate.count(), 1);
    let t: Cap<cap::Thread> = Cap::at(s(1));
    assert_eq!(t.read_registers(&k), Err(Error::NoBuffer));
    assert_eq!(t.write_registers(&k, &[0; IMAGE]), Err(Error::NoBuffer));
    assert_eq!(t.read_faults(&k), Err(Error::NoBuffer));
    let sc: Cap<cap::Sched> = Cap::at(s(1));
    assert_eq!(sc.consumed(&k), Err(Error::NoBuffer));
    assert_eq!(gate.count(), 1);
}

#[test]
fn a_status_is_never_read_as_another() {
    for (status, want) in [
        (0u64, Ok(())),
        (5, Err(Error::Kernel(Refusal::NoRights))),
        (17, Err(Error::Kernel(Refusal::Preempted))),
        (999, Err(Error::Unknown(999))),
        (1 << 16, Err(Error::Unknown(1 << 16))),
        (u64::MAX, Err(Error::Unknown(u64::MAX))),
    ] {
        let gate = Recorder::answering(vec![answer(status, 0, 0, [0; 6])]);
        let t: Cap<cap::Thread> = Cap::at(s(1));
        assert_eq!(t.resume(&Kernel::new(&gate)), want, "{status}");
    }
    // A mapping at an address that is no page's is not sent.
    let gate = Recorder::default();
    let f: Cap<cap::Frame> = Cap::at(s(1));
    assert_eq!(
        f.map(
            &Kernel::new(&gate),
            Cap::at(s(2)),
            0x7008,
            Access::Read,
            None
        ),
        Err(Error::Kernel(Refusal::BadArgument))
    );
    assert_eq!(gate.count(), 0);
}

#[test]
fn a_call_is_made_again_only_as_often_as_its_bound() {
    let busy = || Err::<(), _>(Error::Kernel(Refusal::Busy));
    let mut made = 0;
    let mut between = 0;
    let got = again(
        5,
        || {
            made += 1;
            busy()
        },
        || between += 1,
    );
    assert_eq!(got, Err(Error::Spent(Refusal::Busy)));
    assert_eq!((made, between), (5, 4));
    // It ends at the first answer that is not "again", good or bad.
    let mut made = 0;
    let got = again(
        5,
        || {
            made += 1;
            if made < 3 {
                Err(Error::Kernel(Refusal::Preempted))
            } else {
                Ok(made)
            }
        },
        || {},
    );
    assert_eq!(got, Ok(3));
    let mut made = 0;
    let got: Result<(), _> = again(
        5,
        || {
            made += 1;
            Err(Error::Kernel(Refusal::NoMemory))
        },
        || {},
    );
    assert_eq!((got, made), (Err(Error::Kernel(Refusal::NoMemory)), 1));
    assert_eq!(again(0, || Ok(1), || {}), Err(Error::Spent(Refusal::Busy)));
    // A 2 MiB untyped object zeroes in 32 steps of 64 KiB.
    assert_eq!(retype_tries(21), 32 + columen_rt::RETYPE_MARGIN);
    assert_eq!(retype_tries(12), 1 + columen_rt::RETYPE_MARGIN);
    assert_eq!(columen_abi::ZERO_STEP, 1 << 16);
}

/// A method that answers with a word is believed only when the kernel
/// says it answered with one.
#[test]
fn an_answer_without_its_word_is_not_nought() {
    let one = MessageInfo::new(0, 1, 0).unwrap().raw();
    let gate = Recorder::answering(vec![
        answer(0, 0, one, [77, 0, 0, 0, 0, 0]),
        answer(0, 0, 0, [77, 0, 0, 0, 0, 0]),
    ]);
    let k = Kernel::new(&gate);
    let reply: Cap<cap::Reply> = Cap::at(s(1));
    assert_eq!(reply.meeting(&k), Ok(77));
    assert_eq!(reply.meeting(&k), Err(Error::BadAnswer(0)));
}

/// The registers of each message trap are those the ABI assigns.
#[test]
fn the_message_traps_put_each_thing_in_its_register() {
    let gate = Recorder::default();
    let words = fresh();
    let k = Kernel::new(&gate).with(Buffer::over(&words));
    let (ep, reply, bell) = (Cap::at(s(1)), Cap::at(s(2)), Cap::at(s(3)));
    let long: Vec<u64> = (0..9).map(|n| 0x50 + n).collect();
    let gift = [(s(4), Transfer::Give), (s(5), Transfer::Copy(Rights::READ))];
    let message = Message {
        label: 0x77,
        words: &long,
        caps: &gift,
    };

    ipc::call(&k, ep, &message, 1234).unwrap();
    let r = gate.last();
    assert_eq!(
        (r.trap, r.capability, r.timeout),
        (Trap::Call.raw(), s(1).raw(), 1234)
    );
    assert_eq!(MessageInfo::from_raw(r.info), MessageInfo::new(0x77, 9, 2));
    assert_eq!(r.words, [0x50, 0x51, 0x52, 0x53, 0x54, 0x55]);
    let at = |n: usize| words[n].load(Ordering::Relaxed);
    assert_eq!([at(0), at(1), at(2)], [0x56, 0x57, 0x58]);
    assert_eq!([at(240), at(241)], [s(4).raw(), Transfer::Give.raw()]);
    assert_eq!(
        [at(242), at(243)],
        [s(5).raw(), Transfer::Copy(Rights::READ).raw()]
    );

    ipc::send(&k, ep, &Message::empty(3)).unwrap();
    let r = gate.last();
    assert_eq!((r.trap, r.capability), (Trap::Send.raw(), s(1).raw()));
    assert_eq!(MessageInfo::from_raw(r.info), MessageInfo::new(3, 0, 0));

    let _ = ipc::recv(&k, ep, reply, FOREVER);
    let r = gate.last();
    assert_eq!(
        (r.trap, r.capability, r.second, r.timeout),
        (Trap::Recv.raw(), s(1).raw(), s(2).raw(), FOREVER)
    );

    ipc::reply_recv(
        &k,
        reply,
        ep,
        &Message {
            label: 9,
            words: &[1, 2],
            caps: &[],
        },
        77,
    )
    .unwrap();
    let r = gate.last();
    assert_eq!(
        (r.trap, r.capability, r.second, r.timeout),
        (Trap::ReplyRecv.raw(), s(2).raw(), s(1).raw(), 77)
    );
    assert_eq!(MessageInfo::from_raw(r.info), MessageInfo::new(9, 2, 0));
    assert_eq!(&r.words[..2], &[1, 2]);

    ipc::signal(&k, bell).unwrap();
    assert_eq!(
        (gate.last().trap, gate.last().capability),
        (Trap::Signal.raw(), s(3).raw())
    );
    ipc::wait(&k, bell, 55).unwrap();
    let r = gate.last();
    assert_eq!(
        (r.trap, r.capability, r.timeout),
        (Trap::Wait.raw(), s(3).raw(), 55)
    );
    ipc::yield_now(&k);
    assert_eq!(gate.last().trap, Trap::Yield.raw());

    // A message that needs the buffer is not sent without one.
    let bare = Kernel::new(&gate);
    let before = gate.count();
    assert_eq!(ipc::call(&bare, ep, &message, 0), Err(Error::NoBuffer));
    let caps_only = Message {
        label: 1,
        words: &[],
        caps: &gift[..1],
    };
    assert_eq!(ipc::send(&bare, ep, &caps_only), Err(Error::NoBuffer));
    let many: Vec<u64> = vec![0; 241];
    assert_eq!(
        ipc::call(
            &k,
            ep,
            &Message {
                label: 1,
                words: &many,
                caps: &[]
            },
            0
        ),
        Err(Error::TooLong)
    );
    assert_eq!(gate.count(), before);
}

/// What ends a receive is told apart by the kernel's marks alone.
#[test]
fn a_receive_is_a_message_bits_a_fault_or_an_error() {
    let header = MessageInfo::new(0x21, 7, 1).unwrap().raw();
    let report = MessageInfo::new(1, 5, 0).unwrap().raw() | FAULT_REPORT;
    let odd = (1 << 40) | header;
    let gate = Recorder::answering(vec![
        answer(0, 0xb1, header, [1, 2, 3, 4, 5, 6]),
        answer(0, 0b101, NOTIFIED, [0; 6]),
        answer(0, 0xb2, report, [0x40_1000, 0xdead_0000, 4, 14, 3, 0]),
        answer(19, 0, 0, [0; 6]),
        answer(22 | REPLIED, 0, 0, [0; 6]),
        answer(CAPS_KEPT | REPLIED, 0xb3, header, [0; 6]),
        answer(19 | REPLIED | CAPS_KEPT, 0, 0, [0; 6]),
        answer(ANSWER_LOST, 0xb4, header, [0; 6]),
        answer(19 | ANSWER_LOST, 0, 0, [0; 6]),
        answer(0, 0, odd, [0; 6]),
        answer(0, 0, NOTIFIED | 5, [0; 6]),
        answer(
            0,
            0,
            MessageInfo::new(1, 4, 0).unwrap().raw() | FAULT_REPORT,
            [0; 6],
        ),
        answer(1 << 35, 0, header, [0; 6]),
        answer(0, 0, NOTIFIED | FAULT_REPORT, [0; 6]),
    ]);
    let k = Kernel::new(&gate);
    let hear = || ipc::recv(&k, Cap::at(s(1)), Cap::at(s(2)), FOREVER);

    let got = hear();
    let Ok(Heard::Message(m)) = got.heard else {
        panic!("{got:?}")
    };
    assert_eq!((m.badge, m.label, m.words, m.caps), (0xb1, 0x21, 7, 1));
    assert_eq!(m.first, [1, 2, 3, 4, 5, 6]);
    assert!(!got.replied && !got.caps_kept);

    assert_eq!(hear().heard, Ok(Heard::Notified(0b101)));

    let got = hear();
    let Ok(Heard::Fault(f)) = got.heard else {
        panic!("{got:?}")
    };
    assert_eq!(f.fault, Some(columen_abi::Fault::Page));
    assert_eq!(
        (f.badge, f.instruction, f.address, f.error, f.cause, f.count),
        (0xb2, 0x40_1000, 0xdead_0000, 4, 14, 3)
    );

    let got = hear();
    assert_eq!(got.heard, Err(Error::Kernel(Refusal::TimedOut)));
    assert!(!got.replied);

    let got = hear();
    assert_eq!(got.heard, Err(Error::Kernel(Refusal::PeerGone)));
    assert!(got.replied && !got.caps_kept);

    // The marks come with a message too, whose status has no error.
    let got = hear();
    assert!(matches!(got.heard, Ok(Heard::Message(m)) if m.badge == 0xb3));
    assert!(got.replied && got.caps_kept);

    let got = hear();
    assert_eq!(got.heard, Err(Error::Kernel(Refusal::TimedOut)));
    assert!(got.replied && got.caps_kept);

    // An answer that found nobody: with a message, and an error.
    let got = hear();
    assert!(matches!(got.heard, Ok(Heard::Message(m)) if m.badge == 0xb4));
    assert!(got.answer_lost && !got.replied && !got.caps_kept);
    let got = hear();
    assert_eq!(got.heard, Err(Error::Kernel(Refusal::TimedOut)));
    assert!(got.answer_lost && !got.replied && !got.caps_kept);

    // Headers and status words no kernel writes are said, not read.
    assert_eq!(hear().heard, Err(Error::BadAnswer(odd)));
    assert_eq!(hear().heard, Err(Error::BadAnswer(NOTIFIED | 5)));
    assert!(matches!(hear().heard, Err(Error::BadAnswer(_))));
    let got = hear();
    assert_eq!(got.heard, Err(Error::Unknown(1 << 35)));
    assert!(!got.replied && !got.caps_kept);
    // Beside a mark that is unknown, the gift is still said.
    let odd = Recorder::answering(vec![answer(
        (1 << 35) | CAPS_KEPT | REPLIED,
        0,
        header,
        [0; 6],
    )]);
    let got = ipc::recv(&Kernel::new(&odd), Cap::at(s(1)), Cap::at(s(2)), FOREVER);
    assert!(matches!(got.heard, Err(Error::Unknown(_))));
    assert!(got.caps_kept && !got.replied);
    assert!(matches!(hear().heard, Err(Error::BadAnswer(_))));
}

/// An answer with a capability in it is given so that what became of
/// it is known, whoever calls next (review finding C-RT-5).
#[test]
fn an_answer_given_alone_says_what_became_of_it() {
    let quiet = u64::from(Refusal::NotReady.raw());
    let refused = u64::from(Refusal::BadArgument.raw());
    let timeless = u64::from(Refusal::NotConfigured.raw());
    let header = MessageInfo::new(1, 0, 0).unwrap().raw();
    let gate = Recorder::answering(vec![
        answer(0, 0, 0, [0; 6]),
        answer(quiet | REPLIED, 0, 0, [0; 6]),
        answer(quiet | REPLIED | CAPS_KEPT, 0, 0, [0; 6]),
        answer(quiet | ANSWER_LOST, 0, 0, [0; 6]),
        answer(timeless | REPLIED, 0, 0, [0; 6]),
        answer(timeless | REPLIED | CAPS_KEPT, 0, 0, [0; 6]),
        answer(timeless | ANSWER_LOST, 0, 0, [0; 6]),
        answer(timeless, 0, 0, [0; 6]),
        answer(refused, 0, 0, [0; 6]),
        answer(quiet | REPLIED | 1 << 63, 0, 0, [0; 6]),
        answer(0, 7, header, [0; 6]),
        answer(0, 0b101, NOTIFIED, [0; 6]),
        answer(ANSWER_LOST, 0b10, NOTIFIED, [0; 6]),
        answer(REPLIED | CAPS_KEPT, 0b100, NOTIFIED, [0; 6]),
    ]);
    let k = Kernel::new(&gate);
    let mut slots: Slots = Slots::of_cnode(4, 4).unwrap();
    let block = Untypeds::of(Cap::at(s(5)), 20);
    let nobody = Nobody::make(&k, &block, &mut slots).unwrap();
    let rang = Cell::new(0);
    let give = |k: &Kernel<'_, Recorder>, caps| {
        let answer = Message {
            label: 1,
            words: &[5],
            caps,
        };
        let mut bits = rang.take();
        let went = ipc::hand_over(k, Cap::at(s(2)), &nobody, &answer, &mut bits);
        rang.set(bits);
        went
    };
    assert_eq!(give(&k, &[]), Ok(HandedOver::Whole));
    let first = gate.made.borrow()[1];
    // It waits for nobody, at the endpoint that is nobody's.
    assert_eq!(first.trap, Trap::ReplyRecv.raw());
    assert_eq!(
        (first.capability, first.second),
        (s(2).raw(), SlotAddr::within(4, 1).unwrap().raw())
    );
    assert_eq!(first.timeout, columen_abi::NO_WAIT);
    assert_eq!(give(&k, &[]), Ok(HandedOver::Kept));
    assert_eq!(give(&k, &[]), Ok(HandedOver::Nobody));
    // A server on its caller's time has none for the receive: the
    // answer went all the same, or not, as the kernel says.
    assert_eq!(give(&k, &[]), Ok(HandedOver::Whole));
    assert_eq!(give(&k, &[]), Ok(HandedOver::Kept));
    assert_eq!(give(&k, &[]), Ok(HandedOver::Nobody));
    // It says nothing of the answer: that was not given.
    assert_eq!(give(&k, &[]), Err(Error::Kernel(Refusal::NotConfigured)));
    assert_eq!(give(&k, &[]), Err(Error::Kernel(Refusal::BadArgument)));
    // Beside a mark nobody knows, nothing is taken for an outcome.
    assert!(matches!(give(&k, &[]), Err(Error::Unknown(_))));
    assert!(matches!(give(&k, &[]), Err(Error::BadAnswer(_))));
    assert_eq!(rang.get(), 0);
    // A notification that the server listens to ends this receive as it does
    // any other. It is rung for once: the server has the bits, and is told
    // how the answer went besides.
    assert_eq!(give(&k, &[]), Ok(HandedOver::Whole));
    assert_eq!(rang.get(), 0b101);
    assert_eq!(give(&k, &[]), Ok(HandedOver::Nobody));
    assert_eq!(give(&k, &[]), Ok(HandedOver::Kept));
    assert_eq!(rang.get(), 0b111);
    // Without a buffer nothing is sent.
    let made = gate.made.borrow().len();
    let gift = [(s(9), Transfer::Give)];
    assert_eq!(give(&k, &gift), Err(Error::NoBuffer));
    assert_eq!(gate.made.borrow().len(), made);
}

/// The kernel writes the buffer while a trap is made: a word read
/// after the trap is the word the kernel left, never one kept from
/// before it (review finding C-RT-1).
struct Writes<'a>(&'a [AtomicU64; WORDS]);
impl Gate for Writes<'_> {
    fn enter(&self, r: &mut Registers) {
        self.0[0].store(0xfeed, Ordering::Relaxed);
        self.0[252].fetch_add(1, Ordering::Relaxed);
        r.trap = 0;
        r.info = MessageInfo::new(1, 7, 0).unwrap().raw();
    }
}

#[test]
fn what_the_kernel_writes_during_a_trap_is_read_after_it() {
    let words = fresh();
    let gate = Writes(&words);
    let buffer = Buffer::over(&words);
    let k = Kernel::new(&gate).with(buffer);
    buffer.put_word(0, 1).unwrap();
    let hint = buffer.hint();
    assert_eq!(buffer.word(0), 1);
    let got = ipc::call(&k, Cap::at(s(1)), &Message::empty(1), FOREVER).unwrap();
    assert_eq!(got.words, 7);
    assert_eq!(buffer.word(0), 0xfeed);
    assert_eq!(buffer.hint(), hint + 1);
}

#[test]
fn the_buffer_keeps_to_its_places() {
    let words = fresh();
    let buffer = Buffer::over(&words);
    let at = |n: usize| words[n].load(Ordering::Relaxed);
    let full: Vec<u64> = (1..=234).collect();
    buffer.put_words(&full).unwrap();
    assert_eq!((at(0), at(233), at(234)), (1, 234, 0));
    assert_eq!(buffer.put_words(&vec![9; 235]), Err(Error::TooLong));
    assert_eq!(buffer.put_word(234, 9), Err(Error::TooLong));
    assert_eq!((at(0), at(234)), (1, 0));
    assert_eq!(buffer.word(233), 234);
    assert_eq!(buffer.word(234), 0);

    let three = [(s(1), Transfer::Give); 3];
    buffer.give(&three).unwrap();
    assert_eq!((at(239), at(240), at(245), at(246)), (0, s(1).raw(), 1, 0));
    assert_eq!(
        buffer.give(&[(s(1), Transfer::Give); 4]),
        Err(Error::TooLong)
    );

    let kinds = 1 << 6;
    let taking = Taking::new(2, true, false, kinds).unwrap();
    buffer.take_into(&[s(8), s(9)], taking).unwrap();
    assert_eq!(
        (at(247), at(248), at(249), at(250)),
        (0, s(8).raw(), s(9).raw(), 0)
    );
    assert_eq!(at(251), taking.raw());
    assert_eq!(at(252), 0);
    // The count in what is taken is the count of slots named.
    assert_eq!(buffer.take_into(&[s(8)], taking), Err(Error::TooLong));
    assert_eq!(
        buffer.take_into(&[s(8); 4], Taking::new(3, true, false, kinds).unwrap()),
        Err(Error::TooLong)
    );
}

/// A word of a message is found by its number wherever it came, and
/// one the message does not have is not made up.
#[test]
fn a_message_word_is_found_by_its_number() {
    let words = fresh();
    let gate = Recorder::answering(vec![
        answer(
            0,
            7,
            MessageInfo::new(3, 8, 0).unwrap().raw(),
            [10, 11, 12, 13, 14, 15],
        ),
        answer(
            0,
            7,
            MessageInfo::new(3, 2, 0).unwrap().raw(),
            [10, 11, 12, 13, 14, 15],
        ),
    ]);
    let bare = Kernel::new(&gate);
    let buffer = Buffer::over(&words);
    buffer.put_words(&[16, 17, 18]).unwrap();
    let k = bare.with(buffer);
    let one = |k| ipc::recv(k, Cap::at(s(1)), Cap::at(s(2)), 0).heard;
    let Ok(Heard::Message(m)) = one(&k) else {
        panic!("no message")
    };
    let found: Vec<_> = (0..9).map(|n| m.word(&k, n)).collect();
    assert_eq!(found[..8], [10, 11, 12, 13, 14, 15, 16, 17].map(Some));
    assert_eq!(found[8], None);
    assert_eq!(m.word(&bare, 5), Some(15));
    assert_eq!(m.word(&bare, 6), None);
    let Ok(Heard::Message(short)) = one(&k) else {
        panic!("no message")
    };
    assert_eq!(short.word(&k, 1), Some(11));
    assert_eq!(short.word(&k, 2), None);
}

/// A thread begins as a function that was called: the stack where a
/// return address would be, the two words where arguments are.
#[test]
fn a_thread_begins_as_a_called_function() {
    use columen_rt::start::Begin;
    let begin = Begin {
        entry: 0x1234,
        stack_end: 0x8000,
        with: [5, 6],
    };
    let image = begin.registers().unwrap();
    let place = |r: columen_abi::x86_64::Register| usize::from(r.raw());
    use columen_abi::x86_64::Register;
    for (n, word) in image.iter().enumerate() {
        let want = match n {
            n if n == place(Register::Rsp) => 0x7ff8,
            n if n == place(Register::Rdi) => 5,
            n if n == place(Register::Rsi) => 6,
            16 => 0x1234,
            _ => 0,
        };
        assert_eq!(*word, want, "{n}");
    }
    for bad in [0x8008, 0x8001, 0] {
        assert_eq!(
            Begin {
                stack_end: bad,
                ..begin
            }
            .registers(),
            None
        );
    }
}

/// What a `ReplyRecv` says of its answer, with an error of the receive
/// and with something heard.
#[test]
fn what_became_of_the_answer_before_comes_with_the_next_request() {
    let header = MessageInfo::new(1, 0, 0).unwrap().raw();
    let timeless = u64::from(Refusal::NotConfigured.raw());
    for (status, became) in [
        (0, Some(HandedOver::Whole)),
        (CAPS_KEPT, Some(HandedOver::Kept)),
        (ANSWER_LOST, Some(HandedOver::Nobody)),
        (timeless | REPLIED, Some(HandedOver::Whole)),
        (timeless | REPLIED | CAPS_KEPT, Some(HandedOver::Kept)),
        (timeless | ANSWER_LOST, Some(HandedOver::Nobody)),
        // It was not given.
        (timeless, None),
        (REPLIED | 1 << 63, None),
        (CAPS_KEPT | 1 << 63, Some(HandedOver::Kept)),
    ] {
        let gate = Recorder::answering(vec![answer(status, 7, header, [0; 6])]);
        let k = Kernel::new(&gate);
        let say = Message::empty(1);
        let served = ipc::reply_recv(&k, Cap::at(s(2)), Cap::at(s(3)), &say, FOREVER).unwrap();
        assert_eq!(served.handed_over(), became, "{status:#x}");
    }
}
