//! What goes through the slots that are shared with the stack.

use crate::message::MOST_QUESTION;
use crate::questions::{Questions, Sockets};
use columen_net::Give;
use columen_stack::datagrams::{Head, HEAD};
use columen_stack::work::{Done, MOST_APP_SLOTS};

/// Where servers listen.
const PORT: u16 = 53;
/// The longest answer: what we say that we take.
pub const LONGEST: usize = 1232;

/// The memory of the slots. The stack can write to it at any time.
pub trait Slots {
    /// Read from the start of this one.
    fn read(&self, slot: u8, into: &mut [u8]) -> Option<()>;
    /// Write to it.
    fn write(&mut self, slot: u8, bytes: &[u8]) -> Option<()>;
}

/// The stack says what can't be, or there is less memory than it says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Broken;

/// The slots: the first half is for what comes, and the other for what goes.
#[derive(Clone, Copy, Debug)]
pub struct Post {
    fills: u8,
    many: u8,
    /// A bit for each that the stack has.
    given: u32,
}

fn bit(slot: u8) -> u32 {
    1u32.checked_shl(slot.into()).unwrap_or(0)
}

impl Post {
    /// The stack begins, and all are ours: so many. Nothing if that can't be.
    #[must_use]
    pub fn new(many: u8) -> Option<Post> {
        let fills = many.checked_div(2)?;
        let good = fills > 0 && usize::from(many) <= MOST_APP_SLOTS;
        good.then_some(Post {
            fills,
            many,
            given: 0,
        })
    }

    /// One that a question can go in.
    fn free(&self) -> Option<u8> {
        (self.fills..self.many).find(|slot| self.given & bit(*slot) == 0)
    }

    /// Whether a question could go now.
    #[must_use]
    pub fn can_send(&self) -> bool {
        self.free().is_some()
    }

    /// What the stack is to have: all that are empty, and a question in each
    /// of the others as long as there is one. How many.
    ///
    /// # Errors
    /// [`Broken`].
    pub fn gives<M: Slots, S: Sockets>(
        &mut self,
        questions: &mut Questions,
        (slots, sockets): (&mut M, &mut S),
        now: u64,
        to: &mut [(u8, Give); MOST_APP_SLOTS],
    ) -> Result<usize, Broken> {
        let mut to = to.iter_mut();
        let mut count = 0usize;
        for slot in (0..self.fills).filter(|slot| self.given & bit(*slot) == 0) {
            *to.next().ok_or(Broken)? = (slot, Give::Fill);
            count = count.saturating_add(1);
        }
        self.given |= bit(self.fills).wrapping_sub(1);
        while let Some(slot) = self.free() {
            let mut question = [0; MOST_QUESTION];
            let Some(send) = questions.send(&mut question, sockets, now) else {
                break;
            };
            let head = Head {
                socket: send.socket,
                other: send.server,
                port: PORT,
                lost: 0,
            };
            let mut bytes = [0; HEAD + MOST_QUESTION];
            let (first, rest) = bytes.split_first_chunk_mut::<HEAD>().ok_or(Broken)?;
            *first = head.bytes();
            rest.copy_from_slice(&question);
            let length = send.length.checked_add(HEAD).ok_or(Broken)?;
            let bytes = bytes.get(..length).ok_or(Broken)?;
            slots.write(slot, bytes).ok_or(Broken)?;
            let length = u16::try_from(length).map_err(|_| Broken)?;
            *to.next().ok_or(Broken)? = (slot, Give::Send(length));
            self.given |= bit(slot);
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// This one is ours again, and so it went.
    ///
    /// # Errors
    /// [`Broken`].
    pub fn back<M: Slots>(
        &mut self,
        (slot, how): (u8, Done),
        questions: &mut Questions,
        slots: &M,
        now: u64,
    ) -> Result<(), Broken> {
        if self.given & bit(slot) == 0 {
            return Err(Broken);
        }
        self.given &= !bit(slot);
        // A question that didn't go is asked again in its time, as one that
        // was lost on the way.
        if slot >= self.fills {
            return Ok(());
        }
        // From here on it is our own copy, which nobody can change.
        let mut bytes = [0; HEAD + LONGEST];
        let length = match how {
            Done::Filled(length) => usize::from(length),
            Done::Unreachable | Done::TooLong(_) => HEAD,
            Done::Sent | Done::Refused(_) => return Err(Broken),
        };
        // What is longer than we said can't be to a question: its first bytes
        // are read as if it ended there.
        let bytes = bytes.get_mut(..length.min(HEAD + LONGEST)).ok_or(Broken)?;
        slots.read(slot, bytes).ok_or(Broken)?;
        let (head, message) = bytes.split_first_chunk::<HEAD>().ok_or(Broken)?;
        let head = Head::of(head).ok_or(Broken)?;
        match how {
            Done::Filled(_) => questions.came(head.socket, message, now),
            Done::Unreachable => questions.unreachable(head.socket, now),
            // The way is too narrow for a question, which no server can help.
            _ => {}
        }
        Ok(())
    }
}
