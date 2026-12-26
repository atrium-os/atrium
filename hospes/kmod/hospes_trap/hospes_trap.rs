/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * hospes_trap.rs -- the Rust half of hospes_trap.ko: a process's table of
 * trap ranges, and the checks on it (docs/spec/hospes.md §13 R1, step K1).
 *
 * A process registers ranges of its own address space (a foreign library's
 * text). A system call instruction executed inside one does not run: the
 * kernel raises SIGSYS instead (hospes_trap.c, <sys/systrap.h>).
 *
 * The other kind of table is an allow table: its ranges name the only text
 * that may make system calls (libc, rtld, a runtime's own text), and once it
 * is sealed an instruction anywhere else raises SIGSYS. That is for a host
 * of foreign code that can appear at any address (Peregrinus's Windows
 * lane): the callers it trusts are few and fixed, the code it does not is
 * not. A table is one kind for life; sealing locks it and nothing unseals.
 *
 * The table is append-only: a range is written, then the count is published
 * with release order, so the syscall path reads it without a lock. The
 * caller serialises additions (the process lock). Nothing here allocates,
 * locks, sleeps or panics on any input.
 */
#![cfg_attr(not(test), no_std)]
#![deny(unsafe_code)]

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// Ranges per process. A foreign-library host has one or two libraries.
pub const MAX_RANGES: usize = 16;

// errno values (sys/errno.h).
const EPERM: i32 = 1;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;

#[repr(C)]
pub struct Range {
    start: AtomicUsize,
    end: AtomicUsize,
}

/// Shared with hospes_trap.c, which allocates it zeroed: an empty table.
#[repr(C)]
pub struct Table {
    count: AtomicU32,
    locked: AtomicU32,
    ranges: [Range; MAX_RANGES],
    /// TRAP_INSIDE, ALLOW_BUILDING or ALLOW_SEALED. Last, so the layout
    /// before it is what the first version had.
    allow_only: AtomicU32,
}

/// Length of the instruction that enters the kernel: `syscall`, `sysenter`
/// and `int $0x80` are two bytes each on amd64, `svc` is four on arm64.
#[cfg(target_arch = "x86_64")]
const INSN_LEN: usize = 2;
#[cfg(target_arch = "aarch64")]
const INSN_LEN: usize = 4;

/// The ranges trap (a library host). A zeroed table is this.
const TRAP_INSIDE: u32 = 0;
/// An allow table whose host is still adding its callers: nothing traps.
const ALLOW_BUILDING: u32 = 1;
/// The ranges are the only callers allowed.
const ALLOW_SEALED: u32 = 2;

impl Table {
    /// Must the system call whose instruction ends just before `pc` (the
    /// address the thread returns to) trap? Made from inside a registered
    /// range of a trap table, or, once an allow table is sealed, from
    /// outside all of its ranges. An allow table still being built traps
    /// nothing: the host is registering its own callers.
    pub fn hit(&self, pc: usize) -> bool {
        // Read before the count: the state changes after the last range.
        match self.allow_only.load(Ordering::Acquire) {
            TRAP_INSIDE => self.inside(pc),
            ALLOW_SEALED => !self.whole_inside(pc),
            _ => false,
        }
    }

    fn inside(&self, pc: usize) -> bool {
        let n = (self.count.load(Ordering::Acquire) as usize).min(MAX_RANGES);
        let Some(at) = pc.checked_sub(1) else { return false };
        self.ranges[..n]
            .iter()
            .any(|r| at >= r.start.load(Ordering::Relaxed) && at < r.end.load(Ordering::Relaxed))
    }

    /// Is the whole instruction that ends at `pc` inside one range? An allow
    /// table must not pass an instruction that starts in foreign bytes just
    /// before a range and ends on the range's first byte.
    fn whole_inside(&self, pc: usize) -> bool {
        let n = (self.count.load(Ordering::Acquire) as usize).min(MAX_RANGES);
        let Some(at) = pc.checked_sub(INSN_LEN) else { return false };
        self.ranges[..n]
            .iter()
            .any(|r| at >= r.start.load(Ordering::Relaxed) && pc <= r.end.load(Ordering::Relaxed))
    }

    /// Add `[start, start + len)` to an allow table: text that may still
    /// make system calls once the table is sealed. The first one makes an
    /// empty table an allow table; a table that already has trap ranges is
    /// refused, as is one that is sealed. The caller holds the process lock.
    pub fn allow_add(&self, start: usize, len: usize, user_max: usize) -> i32 {
        match self.allow_only.load(Ordering::Relaxed) {
            TRAP_INSIDE if self.count.load(Ordering::Relaxed) == 0 && self.locked.load(Ordering::Relaxed) == 0 => {
                self.allow_only.store(ALLOW_BUILDING, Ordering::Release);
            }
            ALLOW_BUILDING => {}
            _ => return EPERM,
        }
        self.push(start, len, user_max)
    }

    /// Seal an allow table: from now on its ranges are the only callers
    /// allowed, and it takes no more. `caller_pc` is where this very call
    /// returns to: it must be inside a range, or the process could never
    /// call again (not even to exit). `[tramp, tramp + tramp_len)` is the
    /// kernel's signal trampoline, added here as the last range (skipped
    /// when `tramp_len` is 0). A seal that fails changes nothing; sealing
    /// twice is not an error. The caller holds the process lock. 0 or an
    /// errno.
    pub fn allow_only(&self, caller_pc: usize, tramp: usize, tramp_len: usize, user_max: usize) -> i32 {
        match self.allow_only.load(Ordering::Relaxed) {
            ALLOW_SEALED => return 0,
            ALLOW_BUILDING => {}
            _ => return EPERM,
        }
        if !self.whole_inside(caller_pc) {
            return EINVAL;
        }
        if tramp_len != 0 {
            let e = self.push(tramp, tramp_len, user_max);
            if e != 0 {
                return e;
            }
        }
        self.locked.store(1, Ordering::Relaxed);
        self.allow_only.store(ALLOW_SEALED, Ordering::Release);
        0
    }

    pub fn is_allow_only(&self) -> bool {
        self.allow_only.load(Ordering::Acquire) == ALLOW_SEALED
    }

    /// Make `self` (zeroed, not yet published) a copy of `from`, for a
    /// forked child. The caller holds the parent's process lock.
    pub fn copy_from(&self, from: &Table) {
        let n = (from.count.load(Ordering::Acquire) as usize).min(MAX_RANGES);
        for (to, r) in self.ranges[..n].iter().zip(from.ranges[..n].iter()) {
            to.start.store(r.start.load(Ordering::Relaxed), Ordering::Relaxed);
            to.end.store(r.end.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        self.locked.store(from.locked.load(Ordering::Relaxed), Ordering::Relaxed);
        self.allow_only.store(from.allow_only.load(Ordering::Relaxed), Ordering::Relaxed);
        self.count.store(n as u32, Ordering::Release);
    }

    /// Add `[start, start + len)` to a trap table; `user_max` is the end of
    /// user space. The caller holds the process lock. Returns 0 or an errno.
    pub fn add(&self, start: usize, len: usize, user_max: usize) -> i32 {
        if self.allow_only.load(Ordering::Relaxed) != TRAP_INSIDE {
            return EPERM;
        }
        self.push(start, len, user_max)
    }

    fn push(&self, start: usize, len: usize, user_max: usize) -> i32 {
        if self.locked.load(Ordering::Relaxed) != 0 {
            return EPERM;
        }
        let Some(end) = start.checked_add(len) else { return EINVAL };
        if len == 0 || end > user_max {
            return EINVAL;
        }
        let n = self.count.load(Ordering::Relaxed) as usize;
        if n >= MAX_RANGES {
            return ENOSPC;
        }
        self.ranges[n].start.store(start, Ordering::Relaxed);
        self.ranges[n].end.store(end, Ordering::Relaxed);
        self.count.store(n as u32 + 1, Ordering::Release);
        0
    }

    /// No more ranges after this. The host locks its table once the library
    /// is mapped, before any of the library's code runs.
    pub fn lock(&self) {
        self.locked.store(1, Ordering::Relaxed);
    }

    pub fn count(&self) -> u32 {
        self.count.load(Ordering::Acquire)
    }
}

// The C entry points. `no_mangle` is the only thing the unsafe_code lint
// sees in this module.
#[allow(unsafe_code)]
mod ffi {
    use super::Table;

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_table_size() -> usize {
        core::mem::size_of::<Table>()
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_hit(t: &Table, pc: usize) -> bool {
        t.hit(pc)
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_add(t: &Table, start: usize, len: usize, user_max: usize) -> i32 {
        t.add(start, len, user_max)
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_lock(t: &Table) {
        t.lock()
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_count(t: &Table) -> u32 {
        t.count()
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_allow_add(t: &Table, start: usize, len: usize, user_max: usize) -> i32 {
        t.allow_add(start, len, user_max)
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_allow_only(t: &Table, caller_pc: usize, tramp: usize, tramp_len: usize, user_max: usize) -> i32 {
        t.allow_only(caller_pc, tramp, tramp_len, user_max)
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_is_allow_only(t: &Table) -> bool {
        t.is_allow_only()
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn hospes_trap_copy(to: &Table, from: &Table) {
        to.copy_from(from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> Table {
        Table { count: AtomicU32::new(0), locked: AtomicU32::new(0), ranges: core::array::from_fn(|_| Range { start: AtomicUsize::new(0), end: AtomicUsize::new(0) }), allow_only: AtomicU32::new(0) }
    }

    #[test]
    fn hits_only_inside() {
        let t = empty();
        assert!(!t.hit(0x1000));
        assert_eq!(t.add(0x1000, 0x100, 1 << 47), 0);
        // pc is just after the instruction: one past the range's last byte still hits.
        assert!(t.hit(0x1001));
        assert!(t.hit(0x1100));
        assert!(!t.hit(0x1000));
        assert!(!t.hit(0x1101));
        assert!(!t.hit(0));
    }

    #[test]
    fn bad_ranges_refused() {
        let t = empty();
        assert_eq!(t.add(0x1000, 0, 1 << 47), EINVAL);
        assert_eq!(t.add(usize::MAX - 1, 4, usize::MAX), EINVAL);
        assert_eq!(t.add(1 << 47, 0x1000, 1 << 47), EINVAL);
        for i in 0..MAX_RANGES {
            assert_eq!(t.add(0x1000 * (i + 1), 0x10, 1 << 47), 0);
        }
        assert_eq!(t.add(0x100000, 0x10, 1 << 47), ENOSPC);
        assert_eq!(t.count(), MAX_RANGES as u32);
    }

    #[test]
    fn locked_table_takes_no_more() {
        let t = empty();
        assert_eq!(t.add(0x1000, 0x10, 1 << 47), 0);
        t.lock();
        assert_eq!(t.add(0x2000, 0x10, 1 << 47), EPERM);
        assert!(t.hit(0x1008));
    }

    #[test]
    fn an_allow_table_traps_everything_else_once_sealed() {
        let t = empty();
        assert_eq!(t.allow_add(0x1000, 0x100, 1 << 47), 0);
        // Being built: nothing traps, inside or outside.
        assert!(!t.hit(0x1001));
        assert!(!t.hit(0x5000));
        assert_eq!(t.allow_add(0x8000, 0x100, 1 << 47), 0);
        // The call that seals must itself come from an allowed range.
        assert_eq!(t.allow_only(0x5000, 0, 0, 1 << 47), EINVAL);
        assert!(!t.is_allow_only());
        assert!(!t.hit(0x5000));
        assert_eq!(t.allow_only(0x1010, 0, 0, 1 << 47), 0);
        assert!(t.is_allow_only());
        // Inside the ranges: runs. Anywhere else, the null page included: traps.
        assert!(!t.hit(0x1000 + INSN_LEN));
        assert!(!t.hit(0x8100));
        assert!(t.hit(0x1000));
        assert!(t.hit(0x5000));
        assert!(t.hit(0));
        assert!(t.hit(usize::MAX));
        // Sealed: no more ranges of either kind, and sealing again changes nothing.
        assert_eq!(t.allow_add(0x5000, 0x10, 1 << 47), EPERM);
        assert_eq!(t.add(0x5000, 0x10, 1 << 47), EPERM);
        assert_eq!(t.allow_only(0x5000, 0, 0, 1 << 47), 0);
        assert!(t.hit(0x5000));
    }

    #[test]
    fn an_allow_table_wants_the_whole_instruction_inside() {
        let t = empty();
        assert_eq!(t.allow_add(0x1000, 0x100, 1 << 47), 0);
        assert_eq!(t.allow_only(0x1010, 0, 0, 1 << 47), 0);
        // First whole instruction of the range, and the last one.
        assert!(!t.hit(0x1000 + INSN_LEN));
        assert!(!t.hit(0x1100));
        // Straddles: starts before the range and ends inside it (foreign bytes
        // placed just before allowed text), for every such offset.
        for pc in 0x1001..0x1000 + INSN_LEN {
            assert!(t.hit(pc), "pc {pc:#x}");
        }
        // Starts inside and ends past the end.
        for pc in 0x1101..=0x1100 + INSN_LEN {
            assert!(t.hit(pc), "pc {pc:#x}");
        }
        // Too close to zero to hold an instruction.
        assert!(t.hit(INSN_LEN - 1));
        // The seal itself is held to the same test.
        let u = empty();
        assert_eq!(u.allow_add(0x1000, 0x100, 1 << 47), 0);
        assert_eq!(u.allow_only(0x1001, 0, 0, 1 << 47), EINVAL);
        assert_eq!(u.allow_only(0x1101, 0, 0, 1 << 47), EINVAL);
    }

    #[test]
    fn a_failed_seal_changes_nothing() {
        let t = empty();
        assert_eq!(t.allow_add(0x1000, 0x100, 1 << 47), 0);
        // The caller is outside: refused twice, and the trampoline is not left behind.
        assert_eq!(t.allow_only(0x5000, 0x7000, 0x40, 1 << 47), EINVAL);
        assert_eq!(t.allow_only(0x5000, 0x7000, 0x40, 1 << 47), EINVAL);
        assert_eq!(t.count(), 1);
        assert!(!t.is_allow_only());
        // A trampoline that cannot be a range fails the seal and adds nothing.
        assert_eq!(t.allow_only(0x1010, 1 << 47, 0x40, 1 << 47), EINVAL);
        assert_eq!(t.count(), 1);
        assert!(!t.hit(0x5000));
        // A full table cannot take the trampoline either.
        let full = empty();
        for i in 0..MAX_RANGES {
            assert_eq!(full.allow_add(0x1000 * (i + 1), 0x100, 1 << 47), 0);
        }
        assert_eq!(full.allow_only(0x1010, 0x70_0000, 0x40, 1 << 47), ENOSPC);
        assert!(!full.is_allow_only());
        // The good seal adds it once, and it is then a caller like the rest.
        assert_eq!(t.allow_only(0x1010, 0x7000, 0x40, 1 << 47), 0);
        assert_eq!(t.count(), 2);
        assert!(!t.hit(0x7000 + INSN_LEN));
        assert_eq!(t.allow_only(0x1010, 0x7000, 0x40, 1 << 47), 0);
        assert_eq!(t.count(), 2);
    }

    #[test]
    fn a_table_is_one_kind_for_life() {
        let trap = empty();
        assert_eq!(trap.add(0x1000, 0x100, 1 << 47), 0);
        assert_eq!(trap.allow_add(0x2000, 0x100, 1 << 47), EPERM);
        assert_eq!(trap.allow_only(0x1010, 0, 0, 1 << 47), EPERM);
        assert!(trap.hit(0x1010));
        assert!(!trap.is_allow_only());

        let allow = empty();
        assert_eq!(allow.allow_add(0x1000, 0x100, 1 << 47), 0);
        assert_eq!(allow.add(0x2000, 0x100, 1 << 47), EPERM);
        assert!(!allow.hit(0x2010));

        let locked = empty();
        locked.lock();
        assert_eq!(locked.allow_add(0x1000, 0x100, 1 << 47), EPERM);
        // An empty table cannot be sealed: nothing could call afterwards.
        assert_eq!(empty().allow_only(0x1010, 0, 0, 1 << 47), EPERM);
    }

    #[test]
    fn a_copy_traps_as_its_source() {
        let t = empty();
        assert_eq!(t.allow_add(0x1000, 0x100, 1 << 47), 0);
        assert_eq!(t.allow_only(0x1010, 0, 0, 1 << 47), 0);
        let c = empty();
        c.copy_from(&t);
        assert!(c.is_allow_only());
        assert_eq!(c.count(), 1);
        assert!(!c.hit(0x1000 + INSN_LEN));
        assert!(c.hit(0x5000));
        assert_eq!(c.allow_add(0x5000, 0x10, 1 << 47), EPERM);
    }
}
