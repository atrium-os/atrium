//! The decisions of the hardware layer for arm64 (the note on arm64,
//! `docs/spec/columen-arm64.md`). Nothing here runs yet: the
//! architecture crate and the image that use it come next. What is
//! here is what the review made rules of before any code (A64-1,
//! A64-6) and the step down from EL2, each tested on the host.

pub mod asid;
pub mod board;
pub mod control;
pub mod deliver;
pub mod el2;
pub mod fdt;
pub mod firmware;
pub mod gic;
pub mod lines;
pub mod order;
pub mod places;
pub mod registers;
pub mod tables;
pub mod timer;
pub mod trap;
