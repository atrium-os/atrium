//! Where the image's parts are, for `columen_hal::aarch64::tables::make`
//! to map: the linker script's symbols, and where EL0's first program
//! goes, at [`USER_CODE`], [`USER_STACK`] and [`USER_TRAP`].

use columen_hal::aarch64::tables::Layout;

/// Where EL0's program runs.
pub const USER_CODE: u64 = 0x8000_0000;
/// The top of EL0's stack: the end of the page after the program's.
pub const USER_STACK: u64 = 0x8000_2000;
/// Where EL0 has the trap page.
pub const USER_TRAP: u64 = 0x8000_3000;

unsafe extern "C" {
    safe static __columen_code: u8;
    safe static __columen_constants: u8;
    safe static __columen_user: u8;
    safe static __columen_trap: u8;
    safe static __columen_writable: u8;
    safe static __columen_stack_top: u8;
    safe static __columen_frames: u8;
    safe static __columen_frames_end: u8;
    safe static __columen_image_end: u8;
}

/// What the image writes before its MMU is on, its stack and the frames
/// of its first tables: the start and the end.
pub fn writable() -> (u64, u64) {
    (at(&__columen_writable), at(&__columen_image_end))
}

/// The top of the kernel's stack.
pub fn stack_top() -> u64 {
    at(&__columen_stack_top)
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

/// The image's layout, from its linker script.
pub fn layout() -> Layout {
    Layout {
        code: at(&__columen_code),
        constants: at(&__columen_constants),
        user: at(&__columen_user),
        trap: at(&__columen_trap),
        writable: at(&__columen_writable),
        end: at(&__columen_image_end),
        frames: at(&__columen_frames),
        frames_end: at(&__columen_frames_end),
        user_code: USER_CODE,
        user_stack: USER_STACK,
        user_trap: USER_TRAP,
    }
}
