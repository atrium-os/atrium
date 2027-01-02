//! What the kernel needs of an arm64 machine beyond what every machine
//! has ([`crate::Platform`]). The machine's description, the counter's
//! rate and what the processor has are read by the image before it
//! comes here, through the hardware layer's rules
//! (`columen_hal::aarch64`), and handed over in one
//! [`boot::Given`].

pub mod boot;
pub mod user;

/// The arm64 part of a machine (the note on arm64 §2).
pub trait Platform: crate::Platform {
    /// Turn this core's virtual timer off (`CNTV_CTL_EL0` written 0):
    /// the write the boot times to find the least lead of a timer.
    fn timer_off(&mut self);
}
