//! The lockstep run (design: `docs/spec/columen-core.md` §6).
//!
//! The same sequence of calls goes to the kernel's logic, running over
//! an array that stands for physical memory, and to the executable
//! model. After every call the answers must be equal and the kernel's
//! memory, read back through its headers and slots, must say what the
//! model's state says, field by field. The comparison and the runs are
//! in `tests/`; this crate has no code of its own.
