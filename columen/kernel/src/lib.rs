//! Columen's kernel as a program: what it does from the loader's
//! jump on (hardware layer design §4).
//!
//! All of it is safe code over the hardware layer's traits. The
//! image crate supplies the entry point and a [`Platform`] made of
//! the architecture crate's primitives; the tests here supply one
//! made of arrays, and run the same boot.
//!
//! The boot either reaches the end or stops with a reason that has
//! been written to the serial port. There is no path on which the
//! kernel goes on with something it could not check.
#![no_std]

use columen_hal::devices;
use columen_hal::ram::Words;

pub mod aarch64;
pub mod call;
pub mod first;
pub mod given;
pub mod handed;
pub mod iommu;
pub mod others;
pub mod own;
pub mod rest;
pub mod trap;
pub mod user;
pub mod window;
pub mod x86_64;

#[cfg(feature = "checking")]
pub use rest::SweepsFrom;
pub use rest::{
    Told, LEAST_AHEAD_MICROS, MOST_BLOCKS, MOST_LOST, MOST_OWED_MICROS, MOST_OWED_STEPS,
    MOST_TAKEN, RANDOM_TRIES, ROOT_SLOT_BITS,
};
pub use x86_64::boot::*;

/// What the kernel needs of the machine it runs on, beyond memory.
pub trait Platform {
    /// Physical memory by word.
    type Words: Words + Clone;
    /// The registers of devices, through the kernel's device region.
    type Raw: devices::Raw;
    /// The way to them. Called once, after the boot has mapped the
    /// device region and looked at it, and never if nothing is
    /// mapped there.
    fn devices(&mut self) -> Self::Raw;
    /// Whether this build runs on a machine without an IOMMU, where
    /// every device that may start transfers writes where it likes:
    /// an emulator's, and said with every boot. The kernel proper is
    /// never built so. A machine that has one gets it started
    /// whatever this says.
    fn without_iommu(&self) -> bool {
        false
    }
    /// Whether this processor takes interrupts now. It must not
    /// while the kernel boots: what a device's interrupt may do is
    /// not judged until every IOMMU has answered (review finding
    /// C-H5-26).
    fn interrupts_on(&self) -> bool;
    /// Physical memory, below the bound the loader mapped.
    fn words(&self) -> Self::Words;
    /// How many bytes of physical memory can be reached.
    fn direct(&self) -> u64;
    /// A random number from the processor's generator (`RDRAND`), if
    /// one is ready. Called only when the processor says it has it.
    fn random(&mut self) -> Option<u64>;
    /// A number from the processor's entropy source itself
    /// (`RDSEED`), if one is ready. Called only when the processor
    /// says it has it.
    fn seed(&mut self) -> Option<u64> {
        None
    }
    /// The processor's count of time, for what little it adds to the
    /// key: when exactly each step of the boot happened.
    fn time(&self) -> u64 {
        0
    }
    /// Load the loaded top table again.
    fn reload_root(&mut self);
    /// Whether the boot sets one page aside for the image's own
    /// tests. Never in the kernel proper.
    fn spare(&self) -> bool {
        false
    }
    /// The processor's time counter, for measuring its rate. Apart
    /// from [`Platform::time`], which is read at fixed places for
    /// the key.
    fn counter(&mut self) -> u64 {
        0
    }
    /// How many pages the image wants for what all cores share, and
    /// how many for each core's own state. The boot takes them
    /// before the kernel proper is given any memory and says where
    /// they are ([`Facts::shared`], [`Facts::locals`]); it writes
    /// nothing there.
    fn state(&self) -> (u64, u64) {
        (0, 0)
    }
}
