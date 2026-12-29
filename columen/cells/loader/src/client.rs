//! The other side of the calls: what an asker starts a cell with.
//!
//! Every call has a deadline: the loader is trusted to answer, and a
//! fault of its is heard of by whoever started it only while that one
//! does not wait here.

use crate::calls;
use columen_abi::{Rights, SlotAddr, Taking, Transfer};
use columen_rt::cap::{Cap, Endpoint, Kernel, Sched};
use columen_rt::ipc::{self, Message};
use columen_rt::record::Given;
use columen_rt::{Error, Gate};

/// Why the loader did not do it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed: whether it was done is not known.
    Call(Error),
    /// [`calls::REFUSED`]: nothing changed.
    Refused,
    /// [`calls::LIMIT`].
    Limit,
    /// [`calls::NOT_ALLOWED`].
    NotAllowed,
    /// [`calls::FAILED`], with why.
    Failed(u64),
    /// An answer this does not know.
    Answer(u16),
    /// It was not at its end after [`STEPS`] steps.
    NoEnd,
}

/// How many steps a start or an end is given.
pub const STEPS: u32 = 100_000;

/// The bytes of a file in one message, but for the last.
pub const PART: usize = calls::MOST_PART * 8;

/// A new cell, before it has a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct New {
    /// The most chunks its account is to have.
    pub limit: u64,
    /// The slots of its CNode, as a power of two.
    pub slot_bits: u8,
    /// Its stack, likewise in bytes.
    pub stack_bits: u8,
    /// Whether it gets a way to its account.
    pub account: bool,
}

/// What [`Asker::at_work`] says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AtWork {
    /// The badge of the call the cell took last, or nought.
    pub caller: u64,
    /// For whom that was in the first place, or nought for nobody.
    pub whom: u64,
    /// Whether it was answered: then what the cell does is its own doing.
    pub answered: bool,
}

/// An asker's way to the loader. A cell is named with a number of the
/// asker's choice.
#[derive(Clone, Copy, Debug)]
pub struct Asker(pub Cap<Endpoint>);

impl Asker {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        message: &Message<'_>,
        deadline: u64,
    ) -> Result<[u64; 6], No> {
        // No answer of the loader's brings a capability.
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        let nothing = Taking::new(0, false, false, 0).ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(&[], nothing).map_err(No::Call)?;
        let answer = ipc::call(k, self.0, message, deadline).map_err(No::Call)?;
        match answer.label {
            calls::DONE => Ok(answer.first),
            calls::REFUSED => Err(No::Refused),
            calls::LIMIT => Err(No::Limit),
            calls::NOT_ALLOWED => Err(No::NotAllowed),
            calls::FAILED => Err(No::Failed(answer.first.first().copied().unwrap_or(0))),
            other => Err(No::Answer(other)),
        }
    }

    fn plain<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        label: u16,
        words: &[u64],
        deadline: u64,
    ) -> Result<[u64; 6], No> {
        let caps = &[];
        self.ask(k, &Message { label, words, caps }, deadline)
    }

    /// A new cell with a file of `length` bytes: the numbers of its
    /// accounts, its own and that of its file's copy.
    ///
    /// # Errors
    /// The loader's. After all but [`No::Refused`] it is to be ended.
    pub fn begin<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        length: usize,
        new: &New,
        deadline: u64,
    ) -> Result<(u64, u64), No> {
        let length = u64::try_from(length).map_err(|_| No::Refused)?;
        let words = [
            cell,
            length,
            new.limit,
            u64::from(new.slot_bits),
            u64::from(new.stack_bits),
            u64::from(new.account),
        ];
        self.plain(k, calls::BEGIN, &words, deadline)
            .map(|[own, copy, ..]| (own, copy))
    }

    /// The whole file. `until` is the deadline of a call made now.
    ///
    /// # Errors
    /// The loader's.
    pub fn file<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        file: &[u8],
        until: impl Fn() -> u64,
    ) -> Result<(), No> {
        let mut before = 0u64;
        for part in file.chunks(PART) {
            self.part(k, cell, before, part, until())?;
            let sent = u64::try_from(part.len()).map_err(|_| No::Refused)?;
            before = before.saturating_add(sent);
        }
        Ok(())
    }

    /// The next part of the file, after so many bytes: [`PART`] of
    /// them, or the last. How many are still to come.
    ///
    /// # Errors
    /// The loader's; [`No::Refused`] for more than [`PART`].
    pub fn part<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        before: u64,
        part: &[u8],
        deadline: u64,
    ) -> Result<u64, No> {
        let mut words = [0u64; calls::MOST_PART + 2];
        let mut count = 2usize;
        for (word, bytes) in words.iter_mut().skip(2).zip(part.chunks(8)) {
            let mut whole = [0u8; 8];
            for (to, from) in whole.iter_mut().zip(bytes) {
                *to = *from;
            }
            *word = u64::from_le_bytes(whole);
            count = count.saturating_add(1);
        }
        let [name, went, ..] = &mut words;
        (*name, *went) = (cell, before);
        let said = words.get(..count).filter(|_| part.len() <= PART);
        let said = said.ok_or(No::Refused)?;
        self.plain(k, calls::FILE, said, deadline)
            .map(|[left, ..]| left)
    }

    /// A chunk of its account, for its own objects.
    ///
    /// # Errors
    /// The loader's.
    pub fn memory<G: Gate>(self, k: &Kernel<'_, G>, cell: u64, deadline: u64) -> Result<(), No> {
        let words = [cell, u64::from(Given::Memory.raw()), 0];
        self.plain(k, calls::GIVE, &words, deadline).map(|_| ())
    }

    /// An endpoint or a notification for [`Given::Serves`] or
    /// [`Given::Service`], a copy of what is in `slot` with at most
    /// these rights, and the number to go with it.
    ///
    /// # Errors
    /// The loader's.
    pub fn give<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        (what, number): (Given, u64),
        (slot, rights): (SlotAddr, Rights),
        deadline: u64,
    ) -> Result<(), No> {
        let message = Message {
            label: calls::GIVE,
            words: &[cell, u64::from(what.raw()), number],
            caps: &[(slot, Transfer::Copy(rights))],
        };
        self.ask(k, &message, deadline).map(|_| ())
    }

    /// Start it, and go on until it runs. `time` is configured. Both
    /// it and `parent`, a way that is badged as the asker wants to
    /// know the cell, are copied, and the asker can delete its own of
    /// `time`: with it, it can stop the cell. `until` is the deadline
    /// of a call made now.
    ///
    /// # Errors
    /// The loader's.
    pub fn start<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        time: (Cap<Sched>, bool),
        parent: Cap<Endpoint>,
        until: impl Fn() -> u64,
    ) -> Result<(), No> {
        let mut left = self.first(k, cell, time, parent, until())?;
        for _ in 0..STEPS {
            if left == 0 {
                return Ok(());
            }
            left = self.step(k, cell, until())?;
        }
        Err(No::NoEnd)
    }

    /// The first call of [`Asker::start`]: how much is left to do at
    /// least.
    ///
    /// # Errors
    /// The loader's.
    pub fn first<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        (time, reserve): (Cap<Sched>, bool),
        parent: Cap<Endpoint>,
        deadline: u64,
    ) -> Result<u64, No> {
        let message = Message {
            label: calls::START,
            words: &[cell, u64::from(reserve)],
            caps: &[
                (
                    time.slot(),
                    Transfer::Copy(Rights::READ.union(Rights::WRITE)),
                ),
                (parent.slot(), Transfer::Copy(Rights::WRITE)),
            ],
        };
        self.ask(k, &message, deadline).map(|[left, ..]| left)
    }

    /// Any other call of it: how much is left at least, nought when the
    /// cell runs.
    ///
    /// # Errors
    /// The loader's.
    pub fn step<G: Gate>(self, k: &Kernel<'_, G>, cell: u64, deadline: u64) -> Result<u64, No> {
        self.plain(k, calls::STEP, &[cell], deadline)
            .map(|[left, ..]| left)
    }

    /// One call of [`Asker::end`]: how much is left at least.
    ///
    /// # Errors
    /// The loader's.
    pub fn end_step<G: Gate>(self, k: &Kernel<'_, G>, cell: u64, deadline: u64) -> Result<u64, No> {
        self.plain(k, calls::END, &[cell], deadline)
            .map(|[left, ..]| left)
    }

    /// Other time for a cell that runs, as [`Asker::start`] has it. It is
    /// what a cell needs whose time came from a scheduler that was
    /// started again: that time is gone, and the cell stands still. It is
    /// a reserve if the last one was, or as `reserve` says.
    ///
    /// # Errors
    /// The loader's; [`No::Refused`] if the cell does not run. It can
    /// be made again.
    pub fn retime<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        (time, reserve): (Cap<Sched>, Option<bool>),
        deadline: u64,
    ) -> Result<(), No> {
        let words = [cell, u64::from(reserve == Some(true))];
        let count = if reserve.is_some() { 2 } else { 1 };
        let change = Rights::READ.union(Rights::WRITE);
        let message = Message {
            label: calls::RETIME,
            words: words.get(..count).unwrap_or(&[]),
            caps: &[(time.slot(), Transfer::Copy(change))],
        };
        self.ask(k, &message, deadline).map(|_| ())
    }

    /// At whose work a cell of the asker's is, or was when it stopped.
    ///
    /// # Errors
    /// The loader's; [`No::Refused`] if the cell does not run.
    pub fn at_work<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        deadline: u64,
    ) -> Result<AtWork, No> {
        let [caller, whom, answered, ..] = self.plain(k, calls::AT_WORK, &[cell], deadline)?;
        Ok(AtWork {
            caller,
            whom,
            answered: answered != 0,
        })
    }

    /// End it, whatever it is doing. One that is not there is ended.
    ///
    /// # Errors
    /// The loader's.
    pub fn end<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        cell: u64,
        until: impl Fn() -> u64,
    ) -> Result<(), No> {
        for _ in 0..STEPS {
            if self.end_step(k, cell, until())? == 0 {
                return Ok(());
            }
        }
        Err(No::NoEnd)
    }

    /// How many cells the asker has, for how many there is room, and
    /// how many of the asker's failed or are being ended.
    ///
    /// # Errors
    /// The loader's.
    pub fn state<G: Gate>(self, k: &Kernel<'_, G>, deadline: u64) -> Result<(u64, u64, u64), No> {
        self.plain(k, calls::STATE, &[], deadline)
            .map(|[mine, more, half, ..]| (mine, more, half))
    }
}
