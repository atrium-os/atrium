//! A cell of the tests. It makes one call to whoever started it, with
//! what it finds of itself, and ends by a fault: what it says is
//! held against what it must be by the root task's tour
//! (`columen_root_task::tour`).
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Error, ObjectType, Rights, SlotAddr, Transfer, FOREVER};
    use columen_memory::client::Account;
    use columen_rt::arch::x86_64::{nought_then, stop, touch};
    use columen_rt::cap::{Cap, Endpoint, Kernel, Untyped};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::record::Given;
    use columen_rt::start::Started;
    use columen_rt::Gate;
    use core::sync::atomic::{AtomicU64, Ordering};

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// Words that are only read: more than a page of them and no two
    /// alike, so that a page in another's place is seen.
    static READ: [u64; 700] = words();

    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
    const fn words() -> [u64; 700] {
        // Worked out when this is compiled: an index that is wrong is
        // no program.
        let mut words = [0u64; 700];
        let mut word = 1u64;
        let mut n = 0;
        while n < words.len() {
            word = word.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            words[n] = word;
            n += 1;
        }
        words
    }

    /// What it begins with in the program's file, and is written.
    static WRITTEN: AtomicU64 = AtomicU64::new(0x1234);
    /// What the file has nothing for: noughts, over several pages.
    static NOUGHT: [AtomicU64; 1500] = [const { AtomicU64::new(0) }; 1500];

    fn main(started: Started) -> ! {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let read = READ.iter().enumerate().fold(0u64, |sum, (n, word)| {
            let turn = u32::try_from(n).unwrap_or(0) & 63;
            sum.wrapping_add(word.rotate_left(turn))
        });
        let before = WRITTEN.fetch_add(1, Ordering::Relaxed);
        let mut nought = 0u64;
        for word in &NOUGHT {
            nought |= word.fetch_add(1, Ordering::Relaxed);
        }
        let on_the_stack = u64::try_from((&raw const nought).addr()).unwrap_or(0);
        let (stack, end) = started.record.stack();
        let Some((parent, number)) = started.record.given(Given::Parent) else {
            stop()
        };
        if let Some((loader, PESTER)) = started.record.given(Given::Service) {
            let mut services = started.record.all(Given::Service);
            let other = services.find(|(_, number)| *number != PESTER);
            pester(&k, Cap::at(parent), Cap::at(loader), other);
        }
        if let Some((own, _)) = started.record.given(Given::Account) {
            pages(&k, Cap::at(parent), Account(Cap::at(own)));
        }
        let words = [
            number,
            before,
            WRITTEN.load(Ordering::Relaxed),
            nought,
            read,
            u64::from((stack..end).contains(&on_the_stack)),
            full(&k),
        ];
        let say = Message {
            label: 1,
            words: &words,
            caps: &[],
        };
        // The answer says it was heard, and whether it is to go on
        // for ever. Else a fault of its own ends it.
        let answer = ipc::call(&k, Cap::at(parent), &say, FOREVER);
        while answer.is_ok_and(|a| a.label == STAY) {
            core::hint::spin_loop();
        }
        stop()
    }

    /// The label of the answer after which it goes on for ever.
    const STAY: u16 = 9;

    /// Which of the first 64 slots of its CNode have something in
    /// them, a bit for each: what is asked of each is refused, and
    /// why says it.
    fn full<G: Gate>(k: &Kernel<'_, G>) -> u64 {
        let mut full = 0u64;
        for n in 0..64u32 {
            let slot = SlotAddr::root(n);
            // Into the slot itself, which is not empty if this is
            // something frames can be made from.
            let made = Cap::<Untyped>::at(slot).retype(k, ObjectType::Frame, 12, &[slot]);
            let empty = [Error::EmptySlot, Error::InvalidSlot].map(columen_rt::Error::Kernel);
            if !made.is_err_and(|e| empty.contains(&e)) {
                full |= 1 << n;
            }
        }
        full
    }

    /// The number of a service that is the loader, to be asked again
    /// and again.
    const PESTER: u64 = 2;
    /// After so many calls that were cut short, and one of each kind
    /// that was not, it says how it went.
    const CUT: u64 = 16;

    /// Begin a cell with the loader, send a file that is none, and end
    /// it, over and over, while whoever started this one takes its
    /// time away. A call that this one's time was lent for at that
    /// moment ends with `Cancelled`: those are counted, and those that
    /// were answered, and any others; and which labels were done.
    ///
    /// With a time and the number of a cell that runs, it gives that
    /// cell this time over and over instead.
    ///
    /// (The labels are the loader's, `columen_loader::calls`: that
    /// crate is built with this program's file in its list.)
    fn pester<G: Gate>(
        k: &Kernel<'_, G>,
        parent: Cap<Endpoint>,
        loader: Cap<Endpoint>,
        other: Option<(SlotAddr, u64)>,
    ) -> ! {
        const BEGIN: u16 = 1;
        const FILE: u16 = 2;
        const END: u16 = 6;
        const FAILED: u16 = 4;
        const RETIME: u16 = 8;
        const WORDS: usize = 200;
        const PARTS: u64 = 8;
        const BYTES: u64 = 1600;
        let (mut done, mut cut, mut odd) = (0u64, 0u64, 0u64);
        // A bit for each label that was done once.
        let mut labels = 0u64;
        let all: u64 = if other.is_some() {
            1 << RETIME
        } else {
            1 << BEGIN | 1 << FILE | 1 << END
        };
        let mut ask = |label: u16, words: &[u64], caps: &[(SlotAddr, Transfer)]| {
            let say = Message { label, words, caps };
            let answer = ipc::call(k, loader, &say, FOREVER);
            match answer {
                Ok(a) if a.label != FAILED => {
                    done = done.saturating_add(1);
                    if a.label == 0 {
                        labels |= 1u64.checked_shl(label.into()).unwrap_or(0);
                    }
                }
                Err(columen_rt::Error::Kernel(Error::Cancelled)) => cut = cut.saturating_add(1),
                _ => odd = odd.saturating_add(1),
            }
            if cut >= CUT && labels == all || odd > CUT {
                let say = Message {
                    label: 3,
                    words: &[done, cut, odd, labels],
                    caps: &[],
                };
                let _ = ipc::call(k, parent, &say, FOREVER);
                stop()
            }
            answer.map_or(1, |a| a.first[0])
        };
        loop {
            if let Some((time, cell)) = other {
                let change = Rights::READ.union(Rights::WRITE);
                ask(RETIME, &[cell], &[(time, Transfer::Copy(change))]);
                continue;
            }
            ask(BEGIN, &[1, PARTS * BYTES, 2, 5, 14, 0], &[]);
            for n in 0..PARTS {
                let mut part = [n; WORDS + 2];
                part[0] = 1;
                part[1] = n.saturating_mul(BYTES);
                ask(FILE, &part, &[]);
            }
            for _ in 0..1000 {
                if ask(END, &[1], &[]) == 0 {
                    break;
                }
            }
        }
    }

    /// Get pages, write them, say so, and touch them once more after
    /// the answer: by then they may be gone.
    fn pages<G: Gate>(k: &Kernel<'_, G>, parent: Cap<Endpoint>, own: Account) {
        let Ok((at, pages)) = own.get(k, 3, FOREVER) else {
            stop()
        };
        let words = usize::try_from(pages).unwrap_or(0).saturating_mul(512);
        // SAFETY: the memory manager just gave them to this cell, to
        // be read and written, and no other code here knows of them.
        let nought = unsafe { nought_then(at, words, 0x5a5a) };
        let say = Message {
            label: 2,
            words: &[at, pages, u64::from(nought)],
            caps: &[],
        };
        let _ = ipc::call(k, parent, &say, FOREVER);
        // SAFETY: a page of this cell's, or none by now: then the cell
        // ends here, which is what is looked for.
        let _ = unsafe { touch(at) };
    }
}
