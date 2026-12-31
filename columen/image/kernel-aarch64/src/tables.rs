//! Where the image's parts are, for `columen_hal::aarch64::tables` to
//! map: the linker script's symbols, at their link addresses, and where
//! EL0's first program goes, at [`USER_CODE`], [`USER_STACK`] and
//! [`USER_TRAP`].

use columen_hal::aarch64::tables::{Image, Program};

/// Where EL0's program runs.
pub const USER_CODE: u64 = 0x8000_0000;
/// The top of EL0's stack: the end of the page after the program's.
pub const USER_STACK: u64 = 0x8000_2000;
/// Where EL0 has the trap page.
pub const USER_TRAP: u64 = 0x8000_3000;
/// Where the test image plants a page without `AF` (C-SF-1).
pub const USER_PLANT: u64 = 0x8000_4000;

unsafe extern "C" {
    safe static __columen_code: u8;
    safe static __columen_constants: u8;
    safe static __columen_user: u8;
    safe static __columen_trap: u8;
    safe static __columen_writable: u8;
    safe static __columen_stack_top: u8;
    safe static __columen_fault_stack_top: u8;
    safe static __columen_core_state: u8;
    safe static __columen_kernel_state: u8;
    safe static __columen_frames: u8;
    safe static __columen_frames_end: u8;
    safe static __columen_image_end: u8;
}

/// The boot's stack: from the page above its guard to its top.
pub fn stack() -> (u64, u64) {
    (at(&__columen_writable).wrapping_add(0x1000), stack_top())
}

/// This core's state page: words the kernel keeps for it between
/// entries (one core so far; one page each with the second).
pub fn core_state() -> u64 {
    at(&__columen_core_state)
}

/// What the kernel keeps between entries (`run::Kept`).
pub fn kernel_state() -> u64 {
    at(&__columen_kernel_state)
}

/// The top of the fault stack.
pub fn fault_stack_top() -> u64 {
    at(&__columen_fault_stack_top)
}

/// The top of the boot's stack.
pub fn stack_top() -> u64 {
    at(&__columen_stack_top)
}

/// The address of a symbol the linker script defines.
fn at(symbol: &'static u8) -> u64 {
    let place: *const u8 = symbol;
    u64::try_from(place.addr()).unwrap_or(u64::MAX)
}

/// The image's first byte, at its link address.
pub fn code() -> u64 {
    at(&__columen_code)
}

/// The memory set aside for the tables, at its link addresses.
pub fn frames() -> (u64, u64) {
    (at(&__columen_frames), at(&__columen_frames_end))
}

/// The image's parts, `delta` above where they are in memory.
pub fn image(delta: u64) -> Image {
    Image {
        code: at(&__columen_code),
        constants: at(&__columen_constants),
        user: at(&__columen_user),
        trap: at(&__columen_trap),
        writable: at(&__columen_writable),
        guards: [at(&__columen_writable), at(&__columen_stack_top)],
        end: at(&__columen_image_end),
        delta,
    }
}

/// Where the first program goes.
pub const PROGRAM: Program = Program {
    code: USER_CODE,
    stack: USER_STACK,
    trap: USER_TRAP,
};
