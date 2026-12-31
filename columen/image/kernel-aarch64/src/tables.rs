//! The boot core's first tables, made in the memory the linker set
//! aside, from what `columen_hal::aarch64::tables` decides: the first
//! GiB (devices) as device memory, the image page by page with each
//! part's rights, and one page of a program for EL0 with a page of
//! stack, at [`USER_CODE`] and [`USER_STACK`].

use columen_arch_aarch64::Frames;
use columen_hal::aarch64::tables::{self, Kind, PAGE};

/// Where EL0's program runs.
pub const USER_CODE: u64 = 0x8000_0000;
/// The top of EL0's stack: the end of the page after the program's.
pub const USER_STACK: u64 = 0x8000_2000;

unsafe extern "C" {
    safe static __columen_code: u8;
    safe static __columen_constants: u8;
    safe static __columen_user: u8;
    safe static __columen_user_end: u8;
    safe static __columen_writable: u8;
    safe static __columen_frames: u8;
    safe static __columen_frames_end: u8;
    safe static __columen_image_end: u8;
}

/// The address of a symbol the linker script defines.
fn at(symbol: &'static u8) -> u64 {
    let place: *const u8 = symbol;
    u64::try_from(place.addr()).unwrap_or(u64::MAX)
}

/// The memory set aside for the tables, and where it is.
pub fn frames() -> (u64, u64) {
    (at(&__columen_frames), at(&__columen_frames_end))
}

/// Why the tables could not be made.
#[derive(Debug)]
pub enum Wrong {
    /// The set-aside memory is too small.
    Room,
    /// An entry could not be made or written (an address out of place).
    Entry(u64),
}

impl core::fmt::Display for Wrong {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Wrong::Room => write!(f, "the memory set aside is too small"),
            Wrong::Entry(at) => write!(f, "an entry out of place at {at:#x}"),
        }
    }
}

/// Pages taken in turn from the set-aside memory, each zeroed.
struct Taker<'a> {
    frames: &'a mut Frames,
    next: u64,
}

impl Taker<'_> {
    fn take(&mut self) -> Result<u64, Wrong> {
        let page = self.next;
        let end = page.checked_add(PAGE).ok_or(Wrong::Room)?;
        if end > self.frames.end() {
            return Err(Wrong::Room);
        }
        let mut word = page;
        while word < end {
            if !self.frames.write(word, 0) {
                return Err(Wrong::Entry(word));
            }
            word = word.checked_add(8).ok_or(Wrong::Room)?;
        }
        self.next = end;
        Ok(page)
    }

    /// Write entry `index` of the table at `table`.
    fn set(&mut self, table: u64, index: Option<usize>, entry: Option<u64>) -> Result<(), Wrong> {
        let place = index
            .and_then(|i| u64::try_from(i).ok())
            .and_then(|i| i.checked_mul(8))
            .and_then(|offset| table.checked_add(offset))
            .ok_or(Wrong::Entry(table))?;
        let entry = entry.ok_or(Wrong::Entry(place))?;
        if self.frames.write(place, entry) {
            Ok(())
        } else {
            Err(Wrong::Entry(place))
        }
    }
}

/// Make the tables; the top table's address.
pub fn make(frames: &mut Frames) -> Result<u64, Wrong> {
    let base = frames.base();
    let mut t = Taker { frames, next: base };
    let l0 = t.take()?;
    let l1 = t.take()?;
    let l2 = t.take()?;
    let l3 = t.take()?;
    let user_l2 = t.take()?;
    let user_l3 = t.take()?;
    let user_stack = t.take()?;

    t.set(l0, tables::index(0, 0), tables::table(l1))?;
    // The first GiB: devices.
    t.set(l1, tables::index(0, 1), tables::block(0, 1, Kind::Device))?;
    // The image, in the first 2 MiB of RAM.
    let code = at(&__columen_code);
    let ram = code & !((1 << 21) - 1);
    t.set(l1, tables::index(ram, 1), tables::table(l2))?;
    t.set(l2, tables::index(ram, 2), tables::table(l3))?;
    let parts = [
        (code, at(&__columen_constants), Kind::KernelCode),
        (
            at(&__columen_constants),
            at(&__columen_user),
            Kind::KernelConstant,
        ),
        (
            at(&__columen_user),
            at(&__columen_writable),
            Kind::KernelConstant,
        ),
        (
            at(&__columen_writable),
            at(&__columen_image_end),
            Kind::KernelData,
        ),
    ];
    for (start, end, kind) in parts {
        let mut page = start;
        while page < end {
            t.set(l3, tables::index(page, 3), tables::page(page, kind))?;
            page = page.checked_add(PAGE).ok_or(Wrong::Room)?;
        }
    }
    // EL0's program and stack.
    t.set(l1, tables::index(USER_CODE, 1), tables::table(user_l2))?;
    t.set(user_l2, tables::index(USER_CODE, 2), tables::table(user_l3))?;
    let user = at(&__columen_user);
    t.set(
        user_l3,
        tables::index(USER_CODE, 3),
        tables::page(user, Kind::UserCode),
    )?;
    let stack_page = USER_STACK.checked_sub(PAGE).ok_or(Wrong::Room)?;
    t.set(
        user_l3,
        tables::index(stack_page, 3),
        tables::page(user_stack, Kind::UserData),
    )?;
    Ok(l0)
}
