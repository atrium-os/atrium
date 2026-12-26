/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_rs.rs — crate root of atrium_gpu_amd_rdna2.ko's Rust part: the IP
 * discovery parser and its reduction to `struct rdna2_ip_info`. The table is
 * copied out of device VRAM, so it is parsed in Rust (D2). The exported name
 * is the module's own, so it never collides with the RDNA4 base module's.
 */
#![no_std]

/// The client node's front-end (stage 5c).
#[path = "fe/mod.rs"]
pub mod fe;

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

/// The GC table of the discovery binary into `out`: 0, or a negative code.
///
/// # Safety
/// `bin` points to `len` readable bytes; `out` is a writable
/// `struct rdna2_gc_info` (same layout as `discovery::GcInfo`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_rdna2_gc_info(
    bin: *const u8,
    len: usize,
    out: *mut discovery::GcInfo,
) -> i32 {
    if bin.is_null() || out.is_null() {
        return ipinfo::E_TRUNCATED;
    }
    // SAFETY: per the contract above.
    let (b, o) = unsafe { (core::slice::from_raw_parts(bin, len), &mut *out) };
    ipinfo::fill_gc(b, o)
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

/// The `LOAD_IP_FW` images of one GC 10.3 firmware file (`kind`: 0 SDMA0,
/// 1 CE, 2 PFP, 3 ME, 4 MEC, 5 MEC2, 6 RLC) into `out[..max]`. Returns the
/// count, or a negative code if the file or the kind is refused.
///
/// # Safety
/// `bin` points to `len` readable bytes and `out` to `max` writable
/// `struct rdna2_ip_image`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_rdna2_gfx10_plan(
    kind: u32,
    bin: *const u8,
    len: usize,
    out: *mut fw::IpImage,
    max: usize,
) -> i32 {
    use fw::Gfx10File as F;
    if bin.is_null() || out.is_null() || max < fw::GFX10_MAX_IMAGES {
        return -1;
    }
    let k = match kind {
        0 => F::Sdma0,
        1 => F::Ce,
        2 => F::Pfp,
        3 => F::Me,
        4 => F::Mec,
        5 => F::Mec2,
        6 => F::Rlc,
        _ => return -3,
    };
    // SAFETY: per the contract above (max >= GFX10_MAX_IMAGES checked).
    let (b, o) = unsafe {
        (
            core::slice::from_raw_parts(bin, len),
            &mut *(out as *mut [fw::IpImage; fw::GFX10_MAX_IMAGES]),
        )
    };
    match fw::gfx10_plan(k, b, o) {
        Ok(n) => n as i32,
        Err(_) => -2,
    }
}
