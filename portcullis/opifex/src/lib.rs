//! Opifex, Atrium's package system (docs/spec/opifex.md). The library behind
//! the `opifex` CLI, `opifexd` and the `opifex-check` worker.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod advisory;
pub mod app;
pub mod archive;
pub mod catalogs;
pub mod content;
pub mod daemon;
pub mod driver;
pub mod fdpass;
pub mod fetch;
pub mod font;
pub mod health;
pub mod installed;
pub mod inventory;
pub mod layer;
pub mod moderamen;
pub mod proto;
pub mod renderer;
pub mod revision;
pub mod rp;
pub mod runtime;
pub mod sign;
pub mod updates;

pub mod shared_runtime;

#[cfg(test)]
mod w16_tests {
    use crate::archive::{checked_archive_take, checked_entries_count};
    use crate::content::{link_stays_inside_bytes, valid_rel_path_bytes};

    #[test]
    fn archive_bounds_rel_paths_and_symlink_containment_guards() {
        assert_eq!(checked_archive_take(10, 9), None);
        assert_eq!(checked_archive_take(8, 16), Some(8));
        assert_eq!(checked_entries_count(500_001), None);
        assert_eq!(checked_entries_count(500_000), Some(500_000));

        assert!(!valid_rel_path_bytes(b""));
        assert!(!valid_rel_path_bytes(b"/etc/passwd"));
        assert!(!valid_rel_path_bytes(b"bin/../sbin"));
        assert!(!valid_rel_path_bytes(b"bin/\x1b"));
        assert!(valid_rel_path_bytes(b"bin/app"));

        assert!(!link_stays_inside_bytes(b"bin/tool", b"../../etc/passwd"));
        assert!(!link_stays_inside_bytes(b"bin/tool", b"/usr/lib/foo"));
        assert!(link_stays_inside_bytes(b"bin/tool", b"../lib/foo.so"));
    }
}

#[cfg(kani)]
mod verification {
    use crate::archive::{checked_archive_take, checked_entries_count};
    use crate::content::{link_stays_inside_bytes, valid_rel_path_bytes};

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_rel_path_bytes_blocks_traversal_and_controls() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let slice = &buf[..len];
        if valid_rel_path_bytes(slice) {
            assert!(len > 0);
            assert!(slice[0] != b'/' && slice[len - 1] != b'/');
            assert!(slice != b"." && slice != b"..");
            for &c in slice {
                assert!(c >= 0x20 && c != 0x7f);
            }
        }
        assert!(!valid_rel_path_bytes(b"a/../b"));
        assert!(!valid_rel_path_bytes(b"./x"));
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_link_stays_inside_bytes_prevents_tree_escape() {
        let plen: usize = kani::any();
        let tlen: usize = kani::any();
        kani::assume(plen <= 7 && tlen <= 7);
        let pbuf: [u8; 7] = kani::any();
        let tbuf: [u8; 7] = kani::any();
        let path = &pbuf[..plen];
        let target = &tbuf[..tlen];

        if link_stays_inside_bytes(path, target) {
            assert!(!target.is_empty());
            assert!(target[0] != b'/');
            for &c in target {
                assert!(c >= 0x20 && c != 0x7f);
            }
        }
        assert!(!link_stays_inside_bytes(b"app", b".."));
        assert!(!link_stays_inside_bytes(b"a/b", b"../../c"));
    }

    #[kani::proof]
    fn prove_archive_take_and_entries_count_bounded() {
        let n: u64 = kani::any();
        let left: u64 = kani::any();
        if let Some(len) = checked_archive_take(n, left) {
            assert!(n <= left);
            assert_eq!(len as u64, n);
        }
        if let Some(cnt) = checked_entries_count(n) {
            assert!(cnt <= 500_000 && cnt == n);
        }
    }
}
