//! prelumd (printing.md §6.4): [`daemon`] holds the printers and jobs,
//! [`server`] answers `CLASS_PRINT`, [`launch`] starts workers (through
//! jaild in Atrium: [`jail`]), [`store`] keeps saved printers, [`nearby`]
//! finds printers on the LAN.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod daemon;
#[cfg(target_os = "freebsd")]
pub mod jail;
pub mod launch;
pub mod nearby;
pub mod server;
pub mod sheet;
pub mod store;

mod sharing;

#[cfg(test)]
mod w15_tests {
    use std::time::Duration;

    use prelum_proto::print::op;

    use crate::daemon::{checked_byte_budget, next_retry_wait, retry_max, SPOOL_CAP};
    use crate::sheet::Caller;

    #[test]
    fn spool_budget_retry_backoff_and_caller_acl() {
        assert_eq!(checked_byte_budget(SPOOL_CAP, 1, SPOOL_CAP), None);
        assert_eq!(checked_byte_budget(u64::MAX, 1, SPOOL_CAP), None);
        assert_eq!(checked_byte_budget(1024, 512, SPOOL_CAP), Some(1536));
        assert_eq!(next_retry_wait(Duration::MAX), retry_max());
        assert_eq!(next_retry_wait(Duration::from_secs(5)), Duration::from_secs(10));
        assert!(!Caller::App.may(op::PRINTERS));
        assert!(!Caller::Curia { person: 1000, persona: String::new() }.may(op::PRINT));
        assert!(Caller::Status { person: 1000 }.may(op::JOBS));
        assert!(!Caller::Status { person: 1000 }.may(op::PRINT));
    }
}

#[cfg(kani)]
mod verification {
    use std::time::Duration;

    use prelum_proto::print::op;

    use crate::daemon::{checked_byte_budget, next_retry_wait, retry_max, SPOOL_CAP};
    use crate::sheet::Caller;

    #[kani::proof]
    fn prove_checked_byte_budget_bounds_and_no_overflow() {
        let total: u64 = kani::any();
        let chunk_len: u64 = kani::any();
        let cap: u64 = kani::any();
        match checked_byte_budget(total, chunk_len, cap) {
            Some(next) => {
                assert!(next <= cap);
                assert!(next >= total);
                assert!(next >= chunk_len);
                assert_eq!(next - total, chunk_len);
            }
            None => {
                assert!(total.checked_add(chunk_len).is_none_or(|s| s > cap));
            }
        }
        assert!(checked_byte_budget(u64::MAX - 1, 2, SPOOL_CAP).is_none());
    }

    #[kani::proof]
    fn prove_next_retry_wait_monotonic_and_capped() {
        let secs: u64 = kani::any();
        let nanos: u32 = kani::any();
        kani::assume(nanos < 1_000_000_000);
        let cur = Duration::new(secs, nanos);
        let next = next_retry_wait(cur);
        assert!(next <= retry_max());
        if cur <= retry_max() {
            assert!(next >= cur);
        }
    }

    #[kani::proof]
    fn prove_caller_may_enforces_privilege_separation() {
        let opcode: u16 = kani::any();
        assert!(!Caller::App.may(opcode));
        assert!(Caller::Person.may(opcode));
        let curia = Caller::Curia { person: 1000, persona: String::new() };
        if matches!(opcode, op::PRINT | op::PRINT_PIN | op::PREVIEW | op::SAVE_PDF) {
            assert!(!curia.may(opcode));
        } else {
            assert!(curia.may(opcode));
        }
        let status = Caller::Status { person: 1000 };
        if matches!(
            opcode,
            op::PRINTERS | op::JOBS | op::WATCH | op::CANCEL | op::RELEASE | op::PRINTED_NOTICE
        ) {
            assert!(status.may(opcode));
        } else {
            assert!(!status.may(opcode));
        }
    }
}
