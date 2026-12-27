//! A place in a cell's own address space through which it writes a
//! frame that is for another.

use crate::arch::x86_64::{fill_at, read_at};
use crate::cap::{Cap, Frame, Kernel};
use crate::memory::{Space, Untypeds, BUSY_TRIES};
use crate::sheets::{Paper, Sheets, SHEET, SHEET_BITS};
use crate::slots::Slots;
use crate::{again, ipc, Error, Gate};
use columen_abi::Access;

/// The largest frame written through a window, as a power of two of
/// bytes.
pub const WINDOW_BITS: u8 = 16;

/// Whoever can make a frame with something in it.
pub trait Fill {
    /// Make a frame of `2^bits` bytes from `memory`, its capability
    /// in a free slot of `slots`, with `bytes` at its start and
    /// noughts behind. It is mapped nowhere.
    ///
    /// The frame is made here and not given, so that nobody can have
    /// a reference to what is written.
    ///
    /// # Errors
    /// `BadArgument` for more bytes than the frame has or a frame
    /// above [`WINDOW_BITS`], before any trap; as [`Untypeds::make`];
    /// the kernel's. A frame that was made then stays in its slot and
    /// is not named.
    fn frame<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<Cap<Frame>, Error>;
}

/// The window.
///
/// Safe code cannot make one: over a gate that only says a frame is
/// mapped it would write to whatever is there (review finding
/// C-RT-6).
///
/// ```compile_fail,E0133
/// # use columen_rt::{cap::{Cap, Kernel}, memory::{Space, Untypeds}, slots::Slots};
/// # use columen_rt::{window::Window, Gate, Registers};
/// # use columen_abi::SlotAddr;
/// struct Yes;
/// impl Gate for Yes {
///     fn enter(&self, r: &mut Registers) {
///         r.trap = 0;
///     }
/// }
/// let mut space = Space::new(Cap::at(SlotAddr::root(1)));
/// let memory = Untypeds::of(Cap::at(SlotAddr::root(2)), 20);
/// let mut slots: Slots = Slots::of_cnode(3, 9).unwrap();
/// let k = Kernel::new(&Yes);
/// Window::over(k, 0x10_0000, &mut space, &memory, &mut slots);
/// ```
pub struct Window<'a, G: Gate, const N: usize, const S: usize> {
    k: Kernel<'a, G>,
    at: usize,
    address: u64,
    space: &'a mut Space,
    memory: &'a Untypeds<N>,
    slots: &'a mut Slots<S>,
}

impl<'a, G: Gate, const N: usize, const S: usize> Window<'a, G, N, S> {
    /// A window at `at`; the tables on the way to it are made from
    /// `memory` into `slots`. Nothing for an address that is nought or
    /// no multiple of `2^`[`WINDOW_BITS`].
    ///
    /// # Safety
    /// - Every trap made through `k` goes into the kernel, and its
    ///   answer is the kernel's: when a `Map` says it is done, it is.
    /// - `space` is the address space this program runs in.
    /// - Nothing else in the program ever uses the `2^`[`WINDOW_BITS`]
    ///   bytes from `at` on.
    #[must_use]
    pub unsafe fn over(
        k: Kernel<'a, G>,
        address: u64,
        space: &'a mut Space,
        memory: &'a Untypeds<N>,
        slots: &'a mut Slots<S>,
    ) -> Option<Self> {
        let at = usize::try_from(address).ok()?;
        let whole = address.trailing_zeros() >= u32::from(WINDOW_BITS);
        (at != 0 && whole).then_some(Window {
            k,
            at,
            address,
            space,
            memory,
            slots,
        })
    }
}

impl<G: Gate, const N: usize, const S: usize> Fill for Window<'_, G, N, S> {
    fn frame<const M: usize, const T: usize>(
        &mut self,
        memory: &Untypeds<M>,
        slots: &mut Slots<T>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<Cap<Frame>, Error> {
        let bad = Error::Kernel(columen_abi::Error::BadArgument);
        let size = 1usize.checked_shl(u32::from(bits)).ok_or(bad)?;
        if bits > WINDOW_BITS || bytes.len() > size {
            return Err(bad);
        }
        let k = &self.k;
        let frame: Cap<Frame> = memory.make(k, slots, bits)?;
        if !bytes.is_empty() {
            self.space.map(
                k,
                self.memory,
                self.slots,
                frame,
                self.address,
                Access::Write,
                None,
            )?;
            // SAFETY: by the contract of `over` the frame was just
            // mapped there, to be read and written, and nothing else
            // uses the place. It has at least as many bytes. It was
            // made here, so nothing else has it mapped, and no
            // reference to it is ever made.
            unsafe { fill_at(self.at, bytes) };
            again(BUSY_TRIES, || frame.unmap(k), || ipc::yield_now(k))?;
        }
        Ok(frame)
    }
}

const _: () = assert!(SHEET_BITS <= WINDOW_BITS);

impl<G: Gate, const N: usize, const S: usize> Window<'_, G, N, S> {
    /// Go through `length` bytes of `sheets` from `at` on, a sheet at
    /// a time: each is mapped in the window for `access` while `with`
    /// is told the address of the piece and which of the bytes it is.
    fn pieces(
        &mut self,
        sheets: &Sheets,
        at: u64,
        length: usize,
        access: Access,
        mut with: impl FnMut(usize, core::ops::Range<usize>),
    ) -> Result<(), Error> {
        let bad = Error::Kernel(columen_abi::Error::BadArgument);
        let mut at = usize::try_from(at).map_err(|_| bad)?;
        if at.checked_add(length).ok_or(bad)? > sheets.bytes() {
            return Err(bad);
        }
        let mut done = 0usize;
        while done < length {
            let within = at.checked_rem(SHEET).ok_or(bad)?;
            let here = SHEET
                .saturating_sub(within)
                .min(length.saturating_sub(done));
            let sheet = at.checked_div(SHEET).and_then(|n| sheets.frame(n));
            let sheet = sheet.ok_or(bad)?;
            let next = done.checked_add(here).ok_or(bad)?;
            let k = &self.k;
            let (memory, address) = (self.memory, self.address);
            self.space
                .map(k, memory, self.slots, sheet, address, access, None)?;
            with(self.at.checked_add(within).ok_or(bad)?, done..next);
            again(BUSY_TRIES, || sheet.unmap(k), || ipc::yield_now(k))?;
            at = at.checked_add(here).ok_or(bad)?;
            done = next;
        }
        Ok(())
    }
}

impl<G: Gate, const N: usize, const S: usize> Paper for Window<'_, G, N, S> {
    fn write(&mut self, sheets: &Sheets, at: u64, bytes: &[u8]) -> Result<(), Error> {
        self.pieces(sheets, at, bytes.len(), Access::Write, |there, piece| {
            if let Some(bytes) = bytes.get(piece) {
                // SAFETY: by the contract of `over` the sheet was just
                // mapped in the window, to be read and written, and
                // nothing else uses the place. The piece ends where
                // the sheet does at the latest (`pieces`). A sheet is
                // made by `Sheets` and named to the kernel alone, so
                // no reference to it is alive.
                unsafe { fill_at(there, bytes) };
            }
        })
    }

    fn read(&mut self, sheets: &Sheets, at: u64, into: &mut [u8]) -> Result<(), Error> {
        self.pieces(sheets, at, into.len(), Access::Read, |there, piece| {
            if let Some(into) = into.get_mut(piece) {
                // SAFETY: as in `write`; whoever has the window has
                // it alone, so nobody writes meanwhile.
                unsafe { read_at(there, into) };
            }
        })
    }
}
