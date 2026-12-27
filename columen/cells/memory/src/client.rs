//! The other side of the calls: what an opener and a cell ask with.
//!
//! Every call has a deadline: the manager is trusted to answer, and a
//! fault of its is heard of by whoever started it only while that one
//! does not wait here.

use crate::calls;
use columen_abi::{ObjectType, SlotAddr, Taking, Transfer};
use columen_rt::cap::{Cap, Endpoint, Kernel, Space};
use columen_rt::ipc::{self, Message};
use columen_rt::{Error, Gate};

/// Why the manager did not do it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed: whether it was done is not known.
    Call(Error),
    /// [`calls::REFUSED`].
    Refused,
    /// [`calls::LIMIT`].
    Limit,
    /// [`calls::LATER`]; from a call that asks again by itself, as
    /// often as it may.
    Later,
    /// [`calls::FAILED`], with the kernel's error.
    Failed(u64),
    /// An answer this does not know.
    Answer(u16),
}

/// How often [`patiently`] asks.
pub const TRIES: u32 = 10_000;

/// Ask until the answer is another than [`No::Later`], [`TRIES`]
/// times, and let others run between.
///
/// # Errors
/// The last answer.
pub fn patiently<T, G: Gate>(
    k: &Kernel<'_, G>,
    mut ask: impl FnMut() -> Result<T, No>,
) -> Result<T, No> {
    for _ in 1..TRIES {
        match ask() {
            Err(No::Later) => ipc::yield_now(k),
            other => return other,
        }
    }
    ask()
}

/// One call. `into` is an empty slot for the capability the answer
/// brings, if one is to.
fn ask<G: Gate>(
    k: &Kernel<'_, G>,
    manager: Cap<Endpoint>,
    message: &Message<'_>,
    into: Option<(SlotAddr, ObjectType)>,
    deadline: u64,
) -> Result<[u64; 6], No> {
    let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
    let (slots, kinds) = match &into {
        Some((slot, kind)) => (core::slice::from_ref(slot), 1 << kind.raw()),
        None => (&[][..], 0),
    };
    let some = into.is_some();
    let taking = Taking::new(u8::from(some), some, some, kinds);
    let taking = taking.ok_or(No::Call(Error::TooLong))?;
    buffer.take_into(slots, taking).map_err(No::Call)?;
    let answer = ipc::call(k, manager, message, deadline);
    // The slot is full now, or another's to use: no later message is
    // to name it.
    if let Some(nothing) = Taking::new(0, false, false, 0) {
        buffer.take_into(&[], nothing).map_err(No::Call)?;
    }
    let answer = answer.map_err(No::Call)?;
    match answer.label {
        calls::DONE => Ok(answer.first),
        calls::REFUSED => Err(No::Refused),
        calls::LIMIT => Err(No::Limit),
        calls::LATER => Err(No::Later),
        calls::FAILED => Err(No::Failed(answer.first.first().copied().unwrap_or(0))),
        other => Err(No::Answer(other)),
    }
}

/// A message of at most one word.
fn plain(label: u16, words: &[u64]) -> Message<'_> {
    Message {
        label,
        words,
        caps: &[],
    }
}

/// An opener's way to the manager.
#[derive(Clone, Copy, Debug)]
pub struct Opener(pub Cap<Endpoint>);

/// What there is, as [`crate::State`] and in chunks of
/// `2^chunk_bits` bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    /// As [`crate::State::all`].
    pub all: u64,
    /// As [`crate::State::free`].
    pub free: u64,
    /// As [`crate::State::promised`].
    pub promised: u64,
    /// A chunk's size.
    pub chunk_bits: u64,
    /// As [`crate::State::lost`].
    pub lost: u64,
    /// As [`crate::State::stuck`].
    pub stuck: u64,
}

impl Opener {
    /// Open an account of at most `limit` chunks: its number. The
    /// capability for its cell comes into the empty slot `into`.
    ///
    /// # Errors
    /// The manager's.
    pub fn open<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        limit: u64,
        into: SlotAddr,
        deadline: u64,
    ) -> Result<u64, No> {
        let into = Some((into, ObjectType::Endpoint));
        ask(k, self.0, &plain(calls::OPEN, &[limit]), into, deadline).map(|[number, ..]| number)
    }

    /// Say which address space the account's pages go into.
    ///
    /// # Errors
    /// The manager's.
    pub fn space<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        account: u64,
        space: Cap<Space>,
        deadline: u64,
    ) -> Result<(), No> {
        let rights = columen_abi::Rights::READ.union(columen_abi::Rights::WRITE);
        let message = Message {
            label: calls::SPACE,
            words: &[account],
            caps: &[(space.slot(), Transfer::Copy(rights))],
        };
        ask(k, self.0, &message, None, deadline).map(|_| ())
    }

    /// A chunk of untyped memory for the account's cell, into the
    /// empty slot `into`: its size as a power of two of bytes.
    ///
    /// # Errors
    /// The manager's.
    pub fn allow<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        account: u64,
        into: SlotAddr,
        deadline: u64,
    ) -> Result<u64, No> {
        let into = Some((into, ObjectType::Untyped));
        ask(k, self.0, &plain(calls::ALLOW, &[account]), into, deadline).map(|[bits, ..]| bits)
    }

    /// One step of ending the account: how many are left at least.
    ///
    /// # Errors
    /// The manager's.
    pub fn close<G: Gate>(self, k: &Kernel<'_, G>, account: u64, deadline: u64) -> Result<u64, No> {
        ask(k, self.0, &plain(calls::CLOSE, &[account]), None, deadline).map(|[left, ..]| left)
    }

    /// End the account.
    ///
    /// # Errors
    /// The manager's; [`No::Later`] if it is not at its end after
    /// [`TRIES`] steps.
    pub fn end<G: Gate>(self, k: &Kernel<'_, G>, account: u64, deadline: u64) -> Result<(), No> {
        patiently(k, || match self.close(k, account, deadline)? {
            0 => Ok(()),
            _ => Err(No::Later),
        })
    }

    /// What there is.
    ///
    /// # Errors
    /// The manager's.
    pub fn state<G: Gate>(self, k: &Kernel<'_, G>, deadline: u64) -> Result<State, No> {
        let answer = ask(k, self.0, &plain(calls::STATE, &[]), None, deadline);
        answer.map(|[all, free, promised, chunk_bits, lost, stuck]| State {
            all,
            free,
            promised,
            chunk_bits,
            lost,
            stuck,
        })
    }
}

/// A cell's way to its own account.
#[derive(Clone, Copy, Debug)]
pub struct Account(pub Cap<Endpoint>);

impl Account {
    /// Up to `pages` pages of memory, nought and to be read and
    /// written: where, and how many it is.
    ///
    /// # Errors
    /// The manager's.
    pub fn get<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        pages: u64,
        deadline: u64,
    ) -> Result<(u64, u64), No> {
        patiently(k, || {
            ask(k, self.0, &plain(calls::GET, &[pages]), None, deadline)
        })
        .map(|[at, pages, ..]| (at, pages))
    }

    /// Give back what one [`Account::get`] gave.
    ///
    /// # Errors
    /// The manager's.
    pub fn let_go<G: Gate>(self, k: &Kernel<'_, G>, at: u64, deadline: u64) -> Result<(), No> {
        patiently(k, || {
            ask(k, self.0, &plain(calls::LET_GO, &[at]), None, deadline)
        })
        .map(|_| ())
    }

    /// How many chunks it holds, and the most it can.
    ///
    /// # Errors
    /// The manager's.
    pub fn held<G: Gate>(self, k: &Kernel<'_, G>, deadline: u64) -> Result<(u64, u64), No> {
        ask(k, self.0, &plain(calls::HELD, &[]), None, deadline)
            .map(|[held, limit, ..]| (held, limit))
    }
}
