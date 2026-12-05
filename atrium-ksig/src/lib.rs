//! In-kernel and host verifier for `atrium-klp-sig/1` signed live patches and kernel modules.
//!
//! `no_std` by default (zero heap allocation); `std` feature is optional for host consumers.

#![cfg_attr(all(not(test), not(feature = "std")), no_std)]
#![deny(unsafe_code)]

pub mod envelope;
pub mod ffi;
pub mod verify;

pub use envelope::{
    encode_envelope, encode_header, signing_digest_for_header, SigKind, SignedEnvelope,
    VerifyError, BUILD_ID_SHA1_LEN, BUILD_ID_SHA256_LEN, ENVELOPE_MAGIC, ENVELOPE_SIZE,
    ENVELOPE_VERSION, HEADER_SIGNED_END, MAX_BUILD_ID_LEN, MAX_KEY_ID_LEN, MAX_PAYLOAD_LEN,
    MAX_SIG_DER_LEN, MAX_SIG_SIZE, MAX_TARGET_NAME_LEN, SIGN_DOMAIN,
};
pub use verify::{
    verify_envelope, verify_klp, verify_kmod, BootKey, VerifyWorkspace, MAX_BOOT_KEYS,
};

#[cfg(test)]
mod tests;

#[cfg(all(
    not(test),
    not(feature = "std"),
    not(feature = "no-panic-handler"),
    feature = "kernel-panic"
))]
#[allow(unsafe_code)]
mod panic_glue {
    use core::ffi::c_char;
    use core::panic::PanicInfo;

    unsafe extern "C" {
        fn panic(fmt: *const c_char, ...) -> !;
    }

    #[panic_handler]
    fn ksig_panic(_info: &PanicInfo<'_>) -> ! {
        // SAFETY: FreeBSD kernel `panic(9)` accepts a NUL-terminated format string.
        unsafe { panic(c"atrium_ksig: rust panic".as_ptr()) }
    }
}

#[cfg(all(
    not(test),
    not(feature = "std"),
    not(feature = "no-panic-handler"),
    not(feature = "kernel-panic")
))]
#[panic_handler]
fn ksig_panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
