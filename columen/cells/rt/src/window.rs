//! A place in a cell's own address space through which it writes a
//! frame that is for another.

use crate::arch::x86_64::fill_at;
use crate::cap::{Cap, Frame, Kernel};
use crate::memory::{Space, Untypeds, BUSY_TRIES};
use crate::slots::Slots;
use crate::{again, ipc, Error, Gate};
use columen_abi::Access;

/// The largest frame written through a window, as a power of two of
/// bytes.
pub const WINDOW_BITS: u8 = 16;

/// Whoever can put bytes into a frame.
pub trait Fill<G: Gate> {
    /// Put `bytes` at the start of `frame`, which is `2^bits` bytes,
    /// nowhere mapped and all noughts. Afterwards it is mapped
    /// nowhere again.
    ///
    /// # Errors
    /// `BadArgument` for more bytes than the frame has or a frame
    /// above [`WINDOW_BITS`]; the kernel's. The frame is then not to
    /// be used.
    fn fill(
        &mut self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<(), Error>;
}

/// The window, at an address of the caller's address space where
/// nothing else is ever mapped.
pub struct Window<'a, const N: usize, const S: usize> {
    /// Where: a multiple of `2^`[`WINDOW_BITS`] and not nought.
    pub at: u64,
    /// The caller's address space.
    pub space: &'a mut Space,
    /// What the tables on the way to it are made from.
    pub memory: &'a Untypeds<N>,
    /// The slots they go into.
    pub slots: &'a mut Slots<S>,
}

impl<G: Gate, const N: usize, const S: usize> Fill<G> for Window<'_, N, S> {
    fn fill(
        &mut self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let bad = Error::Kernel(columen_abi::Error::BadArgument);
        let at = usize::try_from(self.at).map_err(|_| bad)?;
        let size = 1usize.checked_shl(u32::from(bits)).ok_or(bad)?;
        if at == 0 || bits > WINDOW_BITS || bytes.len() > size {
            return Err(bad);
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.space.map(
            k,
            self.memory,
            self.slots,
            frame,
            self.at,
            Access::Write,
            None,
        )?;
        // SAFETY: the frame was just mapped there to be read and
        // written, where nothing was (the kernel refuses a second
        // mapping), it has at least as many bytes, and it is taken
        // away again below: no reference was ever made to it.
        unsafe { fill_at(at, bytes) };
        again(BUSY_TRIES, || frame.unmap(k), || ipc::yield_now(k))
    }
}
