//! Counts the entries of `environ` as this library sees the variable: the direct symbol,
//! not libc's getenv. A library linked with the program start file has a private `environ`
//! that nothing sets, and this returns -1.

use std::ffi::c_char;

extern "C" {
    static environ: *const *const c_char;
}

/// The number of entries, or -1 when the array pointer is null.
#[no_mangle]
pub extern "C" fn crosslink_probe_environ_count() -> i32 {
    // SAFETY: `environ` is a pointer-sized variable defined by the program's start file (or,
    // in the faulty link, by this library's copy of it); reading its value is always valid.
    let mut p = unsafe { std::ptr::addr_of!(environ).read() };
    if p.is_null() {
        return -1;
    }
    let mut n = 0;
    // SAFETY: a non-null `environ` points at a null-terminated array of pointers that libc
    // keeps valid; nothing changes the environment while this single-threaded probe runs.
    unsafe {
        while !(*p).is_null() {
            n += 1;
            p = p.add(1);
        }
    }
    n
}
