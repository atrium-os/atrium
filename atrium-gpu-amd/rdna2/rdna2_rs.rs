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
