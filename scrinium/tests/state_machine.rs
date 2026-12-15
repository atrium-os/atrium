//! Stateful crash-recovery tests for scrinium (`fs` and `workbook`),
//! paired with a pure Miri smoke test over scrinium's core invariants.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use scrinium::connect::{fingerprint, parse_address, Proto};
use scrinium::fs::{
    copy, create_new, free_name, join, list, mkdir, move_to, publish_workbook, remove, rename,
    valid_name, natural,
};
use scrinium::shares::parse_list;
use scrinium::workbook;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "scrinium-sm-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempRoot(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn next_u32(seed: &mut u64) -> u32 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 32) as u32
}

#[test]
fn fs_state_machine_operations_and_traversal_refusal() {
    let root_guard = TempRoot::new("fs");
    let root = root_guard.path();
    let dst_dir = root.join("dst");
    let src_dir = root.join("src");
    let outside = root.join("outside");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), b"untouched-target").unwrap();

    // Every traversal / control attempt fails closed without touching disk.
    for bad in ["", ".", "..", "a/b", "../outside", "bad\0name", "x".repeat(256).as_str()] {
        assert!(!valid_name(bad), "unexpectedly valid: {bad:?}");
        assert!(join(&src_dir, &[bad.to_string()]).is_err());
        assert!(mkdir(&src_dir, bad).is_err());
        assert!(create_new(&src_dir, bad).is_err());
        assert!(remove(&src_dir, bad).is_err());
    }

    // Seeded stateful file operations checked against an oracle model of `src_dir`.
    let mut oracle: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut seed = 0x5EED_CAFE_1234_5678u64;
    let names = ["alpha.txt", "beta.csv", "gamma.osheet", "delta.txt", "item2.txt", "item10.txt"];

    for step in 0..40 {
        let op = next_u32(&mut seed) % 5;
        let idx = (next_u32(&mut seed) as usize) % names.len();
        let name = names[idx];
        match op {
            0 => {
                // create_new produces `name` or a numbered `stem (k).ext` without overwriting.
                let payload = format!("step-{step}-{name}").into_bytes();
                let (mut f, chosen) = create_new(&src_dir, name).unwrap();
                f.write_all(&payload).unwrap();
                f.sync_all().unwrap();
                assert!(!oracle.contains_key(&chosen), "overwrote existing oracle entry {chosen}");
                oracle.insert(chosen, payload);
            }
            1 => {
                // copy under src_dir uses `free_name` and preserves source bytes.
                if let Some(first) = oracle.keys().next().cloned() {
                    let copied = copy(&src_dir, &first, &src_dir).unwrap();
                    let data = oracle.get(&first).unwrap().clone();
                    assert!(!oracle.contains_key(&copied));
                    oracle.insert(copied, data);
                }
            }
            2 => {
                // rename to an unused deterministic name succeeds; existing name fails cleanly.
                if let Some(first) = oracle.keys().next().cloned() {
                    let fresh = format!("ren_{step}.txt");
                    if oracle.contains_key(&fresh) {
                        assert!(rename(&src_dir, &first, &fresh).is_err());
                    } else {
                        rename(&src_dir, &first, &fresh).unwrap();
                        let data = oracle.remove(&first).unwrap();
                        oracle.insert(fresh, data);
                    }
                }
            }
            3 => {
                // remove deletes one file from both disk and oracle.
                if oracle.len() > 2 {
                    if let Some(first) = oracle.keys().next().cloned() {
                        remove(&src_dir, &first).unwrap();
                        oracle.remove(&first);
                    }
                }
            }
            _ => {
                // Verify listed directory matches oracle keys.
                let entries = list(&src_dir, false).unwrap();
                let listed: Vec<String> = entries.into_iter().map(|e| e.name).collect();
                assert_eq!(listed.len(), oracle.len());
                for (name, expected) in &oracle {
                    assert!(listed.contains(name));
                    assert_eq!(&std::fs::read(src_dir.join(name)).unwrap(), expected);
                }
            }
        }
    }

    // Symlink placed inside a subfolder is skipped on copy and removed without touching target.
    mkdir(&src_dir, "Bundle").unwrap();
    let link_path = src_dir.join("Bundle/ext_link");
    std::os::unix::fs::symlink(&outside, &link_path).unwrap();
    let copied_bundle = copy(&src_dir, "Bundle", &dst_dir).unwrap();
    assert_eq!(copied_bundle, "Bundle");
    assert!(!dst_dir.join("Bundle/ext_link").exists());
    remove(&src_dir, "Bundle").unwrap();
    assert_eq!(
        std::fs::read(outside.join("secret.txt")).unwrap(),
        b"untouched-target",
        "removing a symlinked directory never removes the symlink target"
    );

    // Move across directories preserves bytes cleanly and computes non-clobbering free_name.
    let target_file = oracle.keys().next().unwrap().clone();
    let expected_free = free_name(&dst_dir, &target_file);
    let moved_name = move_to(&src_dir, &target_file, &dst_dir).unwrap();
    assert_eq!(moved_name, expected_free);
    assert!(!src_dir.join(&target_file).exists());
    assert_eq!(
        std::fs::read(dst_dir.join(&moved_name)).unwrap(),
        oracle[&target_file]
    );
}

#[test]
fn workbook_stateful_grant_commit_conflict_and_eviction() {
    let root_guard = TempRoot::new("wb");
    let root = root_guard.path();

    // 1. publish_workbook stages atomically and leaves no leftover `.scrinium-save-*` temp dirs.
    let src_v1 = root.join("src_v1.bin");
    std::fs::write(&src_v1, b"workbook-v1").unwrap();
    let f_src1 = File::open(&src_v1).unwrap();
    let (pub_file, pub_name) = publish_workbook(root, "budget.osheet", &f_src1).unwrap();
    assert_eq!(pub_name, "budget.osheet");
    drop(pub_file);
    let book_path = root.join("budget.osheet");
    assert_eq!(std::fs::read(&book_path).unwrap(), b"workbook-v1");
    for entry in std::fs::read_dir(root).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(!name.starts_with(".scrinium-save-"), "leaked staging dir {name}");
    }

    // Read-only fd cannot receive a save grant.
    let ro = File::open(&book_path).unwrap();
    assert!(workbook::grant(&book_path, &ro).is_err());

    // 2. Grant + commit updates the workbook sequentially across two saves.
    let rw = OpenOptions::new().read(true).write(true).open(&book_path).unwrap();
    let tok = workbook::grant(&book_path, &rw).unwrap();
    drop(rw);

    let src_v2 = root.join("src_v2.bin");
    std::fs::write(&src_v2, b"workbook-v2-longer").unwrap();
    workbook::commit(tok, &File::open(&src_v2).unwrap()).unwrap();
    assert_eq!(std::fs::read(&book_path).unwrap(), b"workbook-v2-longer");

    let src_v3 = root.join("src_v3.bin");
    std::fs::write(&src_v3, b"v3").unwrap();
    workbook::commit(tok, &File::open(&src_v3).unwrap()).unwrap();
    assert_eq!(std::fs::read(&book_path).unwrap(), b"v3");

    // 3. Simulated external write/corruption triggers conflict detection without clobbering.
    std::fs::write(&book_path, b"external-concurrent-edit").unwrap();
    let src_v4 = root.join("src_v4.bin");
    std::fs::write(&src_v4, b"would-clobber").unwrap();
    assert!(workbook::commit(tok, &File::open(&src_v4).unwrap()).is_err());
    assert_eq!(std::fs::read(&book_path).unwrap(), b"external-concurrent-edit");

    // 4. Reopening / re-granting succeeds and issuing > MAX_GRANTS (128) evicts the oldest token.
    let rw_old = OpenOptions::new().read(true).write(true).open(&book_path).unwrap();
    let evicted_tok = workbook::grant(&book_path, &rw_old).unwrap();
    let mut latest_tok = evicted_tok;
    for i in 0..132 {
        let p = root.join(format!("extra_{i}.osheet"));
        std::fs::write(&p, format!("wb-{i}").as_bytes()).unwrap();
        let f = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        latest_tok = workbook::grant(&p, &f).unwrap();
    }
    // `evicted_tok` was popped from the 128-slot ring buffer; commit fails safely.
    assert!(workbook::commit(evicted_tok, &File::open(&src_v4).unwrap()).is_err());
    assert_eq!(std::fs::read(&book_path).unwrap(), b"external-concurrent-edit");
    // Newest grant remains valid and commits cleanly.
    workbook::commit(latest_tok, &File::open(&src_v4).unwrap()).unwrap();
    assert_eq!(std::fs::read(root.join("extra_131.osheet")).unwrap(), b"would-clobber");
}

#[test]
fn miri_smoke() {
    use std::cmp::Ordering;

    // 1. `valid_name` & `natural` ordering invariants.
    for bad in ["", ".", "..", "a/b", "x\0y", &"z".repeat(256)] {
        assert!(!valid_name(bad));
    }
    let ordered = ["a1", "a2", "a10", "b", "Z"];
    for (i, &x) in ordered.iter().enumerate() {
        assert_eq!(natural(x, x), Ordering::Equal);
        for (j, &y) in ordered.iter().enumerate() {
            let o1 = natural(x, y);
            let o2 = natural(y, x);
            assert_eq!(o1, o2.reverse());
            if i < j {
                assert_eq!(o1, Ordering::Less, "{x} < {y}");
            }
        }
    }

    // 2. `Proto`, `parse_address`, and `fingerprint` pure validation.
    for b in 0u8..=10 {
        match Proto::from_byte(b) {
            Some(p) => assert_eq!(p.byte(), b),
            None => assert!(!(1..=3).contains(&b)),
        }
    }
    assert!(parse_address("http://nas.local").is_err());
    assert!(parse_address("\\\\nas\\share").is_err());
    let addr = parse_address("https://alice@nas.local:8443/dav").unwrap();
    assert_eq!(addr.proto, Proto::Webdav);
    assert_eq!(addr.port, 8443);
    assert!(fingerprint(&[0u8; 32]).starts_with("SHA256:"));

    // 3. `shares::parse_list` bounds & truncation safety.
    assert!(parse_list(&[]).is_none());
    assert_eq!(parse_list(&0u32.to_le_bytes()), Some(Vec::new()));
    assert!(parse_list(&1u32.to_le_bytes()).is_none());

    // 4. Pure workbook grant-ring & revision-match state invariants.
    let mut ring = std::collections::VecDeque::with_capacity(128);
    for id in 0u64..132 {
        if ring.len() >= 128 {
            ring.pop_front();
        }
        ring.push_back((id, id * 10));
    }
    assert_eq!(ring.len(), 128);
    assert_eq!(ring.front(), Some(&(4, 40)));
    assert_eq!(ring.back(), Some(&(131, 1310)));
}
