//! The answer of a call that waited, put where the thread's registers
//! are (`Hardware::deliver` on arm64): the status where the trap number
//! was, what came where the capability was named, and the header and
//! words of a message or of an answer that came with it, in
//! `columen_abi::aarch64`'s places. A function of its own so that the
//! kernel's tests run it (review of 9d35af666: the image wrote the
//! status and the badge alone, and every message on arm64 lost its
//! words).

use crate::aarch64::registers::{Registers, WORDS};
use columen_abi::aarch64 as abi;
use columen_core::{Answered, Header, Mem, MESSAGE_WORDS, THREAD_REGISTERS};

/// Why an answer could not be put.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lost {
    /// The thread is no thread: its message or its body cannot be read.
    NoThread,
}

/// Put the answer: into `on_core`, the registers the core has, if the
/// thread entered here and they have not left since; otherwise by
/// `store` (an address, a word) into the registers the thread keeps,
/// which the core reads when it next leaves for it.
///
/// # Errors
/// [`Lost::NoThread`]: nothing was written.
pub fn deliver<M: Mem>(
    mem: &M,
    on_core: Option<&mut Registers>,
    thread: Header,
    answer: Result<u64, columen_abi::Error>,
    mut store: impl FnMut(u64, u64),
) -> Result<(), Lost> {
    let (status, value) = match answer {
        Ok(value) => (0, value),
        Err(error) => (u64::from(error.raw()), 0),
    };
    // What an earlier answer the thread made went without, beside how
    // this one ended (kernel spec §6.1.2).
    let status = match thread.untold(mem).map_err(|_| Lost::NoThread)? {
        Answered::Whole => status,
        answered => status | answered.marks(),
    };
    // The words the thread carries until now (kernel design §6.1). An
    // error comes alone.
    let message = match answer {
        Ok(_) => thread.message(mem).map_err(|_| Lost::NoThread)?,
        Err(_) => None,
    };
    let mut places = [(abi::TRAP, status); 3 + MESSAGE_WORDS];
    let mut count = 2usize;
    if let Some(place) = places.get_mut(1) {
        *place = (abi::CAPABILITY, value);
    }
    if let Some(message) = message {
        let words = abi::WORDS.into_iter().zip(message.words);
        let all = core::iter::once((abi::INFO, message.info)).chain(words);
        for (place, word) in places.iter_mut().skip(2).zip(all) {
            *place = word;
            count = count.saturating_add(1);
        }
    }
    let places = places.into_iter().take(count);
    if let Some(r) = on_core {
        let mut general: [u64; WORDS] = r.words();
        for (register, word) in places {
            if let Some(place) = general.get_mut(usize::from(register.raw())) {
                *place = word;
            }
        }
        *r = Registers::from_words(&general);
        return Ok(());
    }
    let at = thread
        .body(mem)
        .ok()
        .and_then(|body| body.raw().checked_add(THREAD_REGISTERS))
        .ok_or(Lost::NoThread)?;
    for (register, word) in places {
        store(
            at.wrapping_add(u64::from(register.raw()).wrapping_mul(8)),
            word,
        );
    }
    Ok(())
}
