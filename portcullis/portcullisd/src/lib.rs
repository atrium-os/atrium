//! portcullisd library — currently exports the `jaild_client`
//! module so smoke binaries (and, later, the daemon's main.rs)
//! can drive jaild directly without each caller re-implementing
//! the framing + SCM_RIGHTS dance.
//!
//! The existing portcullisd `main.rs` predates the privsep
//! architecture and shells out to `jail(8)` itself; that path
//! gets migrated to `jaild_client` over the course of Phase 4.

#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// Boot order: `after` edges, classes, held dependents (fast-boot.md §6).
pub mod boot_graph;
pub mod cdm;
pub mod govern;
pub mod holds;
pub mod home;
pub mod host_mount;
pub mod init_phase;
pub mod jaild_client;
pub mod jail_request;
pub mod jaild_jail;
/// Settings' Apps page (curia.md §13).
pub mod access;
pub mod background;
pub mod crossing;
/// Opening files in apps (opening-files.md §6.2).
pub mod links;
pub mod listeners;
pub mod opens;
pub mod pane;
pub mod pictures;
pub mod persona_colours;
pub mod persona_last;
pub mod portal;
/// The manifest trust gate, re-exported so existing call sites keep working.
/// It lives in `portcullis-trust` so the CLI and `atrium-launch` share it
/// rather than each carrying their own answer (they did).
pub use portcullis_trust as manifest_trust;
/// Rate and concurrency limits for the one-shot jail path — the first daemon
/// verb a program calls in a loop rather than a person clicking something.
pub mod ratelimit;
pub mod reload_protocol;
/// Renderer extension generation/output leases and active-worker authority re-evaluation.
pub mod renderer_leases;
/// A persona's route domain (vpn.md §5.4).
pub mod route_domain;
pub mod session_jail;
pub mod supervisor;
pub mod provider;
/// What a system worker's bundle may be, and its per-caller bounds.
pub mod system_worker;
pub mod system_services;
pub mod volumes_client;

pub mod workbook_owner;
pub mod workbook_versions;

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn concurrency_service_name_timeout_and_link_bounds() {
        assert_eq!(ratelimit::checked_concurrency_room(0, 2, 0, 4), Some((1, 1)));
        assert_eq!(ratelimit::checked_concurrency_room(2, 2, 0, 4), None);
        assert_eq!(ratelimit::checked_concurrency_room(0, 2, 4, 4), None);
        assert_eq!(ratelimit::checked_concurrency_room(usize::MAX, usize::MAX, 0, 4), None);

        assert!(reload_protocol::valid_service_name_bytes(b"atrium-arcad.1_v2"));
        assert!(!reload_protocol::valid_service_name_bytes(b"-bad"));
        assert!(!reload_protocol::valid_service_name_bytes(b"a..b"));
        assert!(!reload_protocol::valid_service_name_bytes(&[b'a'; 65]));
        assert!(reload_protocol::valid_timeout_ms(reload_protocol::MIN_TIMEOUT_MS));
        assert!(reload_protocol::valid_timeout_ms(reload_protocol::MAX_TIMEOUT_MS));
        assert!(!reload_protocol::valid_timeout_ms(reload_protocol::MIN_TIMEOUT_MS - 1));
        assert!(!reload_protocol::valid_timeout_ms(reload_protocol::MAX_TIMEOUT_MS + 1));

        assert!(links::valid_link_bytes(b"mailto:alice@example.com"));
        assert!(!links::valid_link_bytes(b""));
        assert!(!links::valid_link_bytes(b"https://bad space"));
        assert!(!links::valid_link_bytes(b"https://bad\nline"));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_ratelimit_concurrency_room_bounded() {
        let held_user: usize = kani::any();
        let per_user: usize = kani::any();
        let held_total: usize = kani::any();
        let global_cap: usize = kani::any();
        match ratelimit::checked_concurrency_room(held_user, per_user, held_total, global_cap) {
            Some((nu, nt)) => {
                assert!(held_user < per_user && held_total < global_cap);
                assert_eq!(nu, held_user + 1);
                assert_eq!(nt, held_total + 1);
                assert!(nu <= per_user && nt <= global_cap);
            }
            None => {
                assert!(
                    held_user >= per_user
                        || held_total >= global_cap
                        || held_user == usize::MAX
                        || held_total == usize::MAX
                );
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_reload_service_name_and_timeout_bounds() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if reload_protocol::valid_service_name_bytes(slice) {
            assert!(!slice.is_empty() && slice[0].is_ascii_alphanumeric());
        }
        let ms: u64 = kani::any();
        assert_eq!(
            reload_protocol::valid_timeout_ms(ms),
            ms >= reload_protocol::MIN_TIMEOUT_MS && ms <= reload_protocol::MAX_TIMEOUT_MS
        );
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_links_valid_link_bytes_printable_and_bounded() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        let ok = links::valid_link_bytes(slice);
        if slice.is_empty() {
            assert!(!ok);
        }
        if ok {
            let mut i = 0;
            while i < slice.len() {
                assert!((0x21..0x7f).contains(&slice[i]));
                i += 1;
            }
        }
    }
}
