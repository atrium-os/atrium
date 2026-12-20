/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_rs.rs — crate root of atrium_gpu_amd_rdna2.ko's Rust part: the IP
 * discovery parser and its reduction to `struct rdna2_ip_info`. The table is
 * copied out of device VRAM, so it is parsed in Rust (D2). The exported name
 * is the module's own, so it never collides with the RDNA4 base module's.
 */
#![no_std]

#[allow(dead_code)]
#[path = "../rs/discovery.rs"]
pub mod discovery;
#[path = "../rs/ipinfo.rs"]
pub mod ipinfo;

/// # Safety
/// `bin` points to `len` readable bytes and `out` to a writable
/// `struct rdna2_ip_info` (same layout as `ipinfo::IpInfo`), both for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_rdna2_discovery_parse(
    bin: *const u8,
    len: usize,
    out: *mut ipinfo::IpInfo,
) -> i32 {
    if bin.is_null() || out.is_null() {
        return ipinfo::E_TRUNCATED;
    }
    // SAFETY: per the contract above.
    let (b, o) = unsafe { (core::slice::from_raw_parts(bin, len), &mut *out) };
    ipinfo::fill(b, o)
}

#[allow(dead_code)]
#[path = "../rs/fw.rs"]
pub mod fw;

/// The PSP table of contents image inside a v1.x TOC file: writes its byte
/// offset and size and returns 0, or a negative code if the file is refused.
///
/// # Safety
/// `bin` points to `len` readable bytes; `off` and `size` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_rdna2_psp_toc(
    bin: *const u8,
    len: usize,
    off: *mut u32,
    size: *mut u32,
) -> i32 {
    if bin.is_null() || off.is_null() || size.is_null() {
        return -1;
    }
    // SAFETY: per the contract above.
    let b = unsafe { core::slice::from_raw_parts(bin, len) };
    match fw::PspTocV1::parse(b) {
        Ok(t) => {
            // SAFETY: per the contract above.
            unsafe {
                *off = t.image.offset;
                *size = t.image.size;
            }
            0
        }
        Err(_) => -2,
    }
}
