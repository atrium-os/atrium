//! The thread's message buffer (kernel spec §6.1.3,
//! `columen_abi::buffer`).
//!
//! One frame the thread shares with the kernel. The kernel writes the
//! words of a message delivered to the thread there, and it writes the
//! hint word **at any moment, from any core**. So the buffer is never
//! held as `&mut`: it is 512 atomic words, read and written one at a
//! time.

use crate::Error;
use columen_abi::{buffer as at, SlotAddr, Taking, Transfer};
use core::sync::atomic::{AtomicU64, Ordering};

/// The words of a buffer.
pub const WORDS: usize = 512;
const _: () = assert!(at::WORDS == 512);

/// The most message words that lie in the buffer.
pub const MOST_WORDS: usize = 234;
const _: () = assert!(
    columen_abi::MAX_MESSAGE_WORDS - columen_abi::REGISTER_WORDS == 234 && at::MESSAGE == 0
);

/// The most capabilities a message carries.
pub const MOST_CAPS: usize = 3;
const _: () = assert!(columen_abi::MAX_TRANSFER_CAPS == 3);

/// A thread's message buffer.
#[derive(Clone, Copy)]
pub struct Buffer<'a> {
    words: &'a [AtomicU64; WORDS],
}

impl<'a> Buffer<'a> {
    /// The buffer over these words. On a machine the words are the
    /// mapped frame ([`crate::arch`]); in a test, any array.
    #[must_use]
    pub const fn over(words: &'a [AtomicU64; WORDS]) -> Buffer<'a> {
        Buffer { words }
    }

    fn load(&self, place: usize) -> u64 {
        self.words
            .get(place)
            .map_or(0, |w| w.load(Ordering::Relaxed))
    }

    fn store(&self, place: usize, word: u64) -> Option<()> {
        self.words.get(place)?.store(word, Ordering::Relaxed);
        Some(())
    }

    /// Message word `6 + n`: the `n`th of those registers do not
    /// carry. Nought beyond the last.
    #[must_use]
    pub fn word(&self, n: usize) -> u64 {
        if n >= MOST_WORDS {
            return 0;
        }
        self.load(usize::from(at::MESSAGE).saturating_add(n))
    }

    /// Put message word `6 + n`.
    ///
    /// # Errors
    /// [`Error::TooLong`] for a word beyond the last.
    pub fn put_word(&self, n: usize, word: u64) -> Result<(), Error> {
        if n >= MOST_WORDS {
            return Err(Error::TooLong);
        }
        self.store(usize::from(at::MESSAGE).saturating_add(n), word)
            .ok_or(Error::TooLong)
    }

    /// Put the message words that registers do not carry.
    ///
    /// # Errors
    /// [`Error::TooLong`] for more than [`MOST_WORDS`]; nothing is
    /// written then.
    pub fn put_words(&self, words: &[u64]) -> Result<(), Error> {
        if words.len() > MOST_WORDS {
            return Err(Error::TooLong);
        }
        for (n, word) in words.iter().enumerate() {
            self.store(usize::from(at::MESSAGE).saturating_add(n), *word)
                .ok_or(Error::TooLong)?;
        }
        Ok(())
    }

    /// Name the capabilities the next message carries, and how each
    /// travels. The message's header counts them.
    ///
    /// # Errors
    /// [`Error::TooLong`] for more than [`MOST_CAPS`]; nothing is
    /// written then.
    pub fn give(&self, caps: &[(SlotAddr, Transfer)]) -> Result<(), Error> {
        if caps.len() > MOST_CAPS {
            return Err(Error::TooLong);
        }
        for (n, (slot, how)) in caps.iter().enumerate() {
            let place = usize::from(at::GIVEN).saturating_add(n.saturating_mul(2));
            self.store(place, slot.raw()).ok_or(Error::TooLong)?;
            self.store(place.saturating_add(1), how.raw())
                .ok_or(Error::TooLong)?;
        }
        Ok(())
    }

    /// Name the slots the next receive, or the answer of the next
    /// call, puts capabilities into, and what is accepted. With no
    /// slots, nothing is taken.
    ///
    /// # Errors
    /// [`Error::TooLong`] for more than [`MOST_CAPS`] slots, or a
    /// `taking` that counts other than `slots.len()`; nothing is
    /// written then.
    pub fn take_into(&self, slots: &[SlotAddr], taking: Taking) -> Result<(), Error> {
        if slots.len() > MOST_CAPS || usize::from(taking.slots()) != slots.len() {
            return Err(Error::TooLong);
        }
        for (n, slot) in slots.iter().enumerate() {
            self.store(usize::from(at::TAKEN).saturating_add(n), slot.raw())
                .ok_or(Error::TooLong)?;
        }
        self.store(usize::from(at::TAKING), taking.raw())
            .ok_or(Error::TooLong)
    }

    /// The hint word (kernel spec §6.2d): it changes whenever a caller
    /// this thread took in a receive is let go without an answer. A
    /// server keeps the value it last saw and, when this is another,
    /// asks `Reply.Meeting` for the requests it has in hand. The word
    /// only says when to ask.
    #[must_use]
    pub fn hint(&self) -> u64 {
        self.load(usize::from(at::HINT))
    }

    /// The registers of a thread as `Thread.ReadRegisters` left them,
    /// or as `Thread.WriteRegisters` is to find them: they lie where
    /// the message words do.
    #[must_use]
    pub fn image(&self) -> [u64; IMAGE] {
        let mut image = [0u64; IMAGE];
        for (n, word) in image.iter_mut().enumerate() {
            *word = self.word(n);
        }
        image
    }

    /// Put the registers `Thread.WriteRegisters` is to write.
    ///
    /// # Errors
    /// None in practice: an image is shorter than the message area.
    pub fn put_image(&self, image: &[u64; IMAGE]) -> Result<(), Error> {
        self.put_words(image)
    }
}

/// The words of a thread's registers
/// ([`columen_abi::x86_64::REGISTER_IMAGE`]).
pub const IMAGE: usize = 20;
const _: () = assert!(columen_abi::x86_64::REGISTER_IMAGE == 20 && IMAGE <= MOST_WORDS);
