//! Where the image's parts are, for `columen_hal::aarch64::tables` to
//! map: the linker script's symbols, at their link addresses, and where
//! EL0's first program goes, at [`USER_CODE`], [`USER_STACK`] and
//! [`USER_TRAP`].

use columen_arch_aarch64::{own, CALL_BELOW, FAULT_STACK};
use columen_hal::aarch64::fdt::CPUS;
use columen_hal::aarch64::tables::{guards, Image, Program};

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
    safe static __columen_core_state: u8;
    safe static __columen_kernel_state: u8;
    safe static __columen_cores: u8;
    safe static __columen_cores_end: u8;
    safe static __columen_frames: u8;
    safe static __columen_frames_end: u8;
    safe static __columen_image_end: u8;
}

/// One other core's: a guard page, its call stack, a guard page, its
/// fault stack, its state page (`kernel.ld`).
pub const AREA: u64 = 0x9000;
/// Its call stack's bytes.
pub const CALL_STACK: u64 = 0x4000;
const _: () = assert!(AREA == 0x1000 + CALL_STACK + CALL_BELOW + 0x1000);
const _: () = assert!(CALL_BELOW == 0x1000 + FAULT_STACK);

/// This core's call stack: from the page above its guard to its top.
/// The boot core's is the boot's stack.
pub fn stack() -> (u64, u64) {
    let top = call_top();
    if top == stack_top() {
        (at(&__columen_writable).wrapping_add(0x1000), top)
    } else {
        (top.wrapping_sub(CALL_STACK), top)
    }
}

/// The top of this core's call stack, by its state page.
pub fn call_top() -> u64 {
    core_state().wrapping_sub(CALL_BELOW)
}

/// This core's fault stack.
pub fn fault_stack() -> (u64, u64) {
    let top = core_state();
    (top.wrapping_sub(FAULT_STACK), top)
}

/// This core's state page: words the kernel keeps for it between
/// entries, where `TPIDR_EL1` says.
pub fn core_state() -> u64 {
    own()
}

/// The state page of the image's `slot`th core: 0 the boot core's,
/// the others' after it, none past what the linker set aside.
pub fn state_of(slot: usize) -> Option<u64> {
    if slot == 0 {
        return Some(at(&__columen_core_state));
    }
    let n = u64::try_from(slot).ok()?.checked_sub(1)?;
    let state = at(&__columen_cores)
        .checked_add(n.checked_mul(AREA)?)?
        .checked_add(AREA.checked_sub(0x1000)?)?;
    (state < at(&__columen_cores_end)).then_some(state)
}

/// What the kernel keeps between entries (`run::Kept`).
pub fn kernel_state() -> u64 {
    at(&__columen_kernel_state)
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
        guards: {
            let others = (1..CPUS).filter_map(state_of).flat_map(|state| {
                let area = state.wrapping_sub(AREA - 0x1000);
                [area, area.wrapping_add(0x1000 + CALL_STACK)]
            });
            let mut all = [0; 2 * CPUS];
            let list = [at(&__columen_writable), at(&__columen_stack_top)]
                .into_iter()
                .chain(others);
            for (to, from) in all.iter_mut().zip(list) {
                *to = from;
            }
            guards(&all, at(&__columen_writable))
        },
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
