//! The decoder against crafted archives (archive.md §8 A0): every format,
//! damage, bombs, odd names, pages, and reading out of order.

use std::fs::File;
use std::io::Write;

use atrium_archive_decode::decode::Decoder;
use atrium_archive_decode::names::{parts, Refused};
use atrium_archive_decode::{Answer, Ask, Entry, Format, Kind, CHUNK, PAGE};

fn file(bytes: &[u8]) -> File {
    let mut f = tempfile::tempfile().unwrap();
    f.write_all(bytes).unwrap();
    f
}

fn open(d: &mut Decoder, bytes: &[u8]) -> Result<Format, String> {
    match d.call(Ask::Open, Some(file(bytes)))? {
        Answer::Opened { format } => Ok(format),
        a => panic!("{a:?}"),
    }
}

fn list(d: &mut Decoder) -> (Vec<Entry>, Option<String>, usize) {
    let (mut all, mut from, mut pages) = (Vec::new(), 0, 0);
    loop {
        match d.call(Ask::List { from }, None).unwrap() {
            Answer::Page { entries, next, stopped } => {
                pages += 1;
                all.extend(entries);
                match next {
                    Some(n) => from = n,
                    None => return (all, stopped, pages),
                }
            }
            a => panic!("{a:?}"),
        }
    }
}

fn read(d: &mut Decoder, index: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        match d.call(Ask::Read { index, at: out.len() as u64 }, None)? {
            Answer::Bytes { data, end } => {
                assert!(data.len() <= CHUNK);
                out.extend(data);
                if end {
                    return Ok(out);
                }
            }
            a => panic!("{a:?}"),
        }
    }
}

fn pattern(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    (0..n).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect()
}

fn header(name: &[u8], kind: tar::EntryType, size: u64) -> tar::Header {
    let mut h = tar::Header::new_ustar();
    // Raw name bytes: Builder's set_path refuses `..`, and a hostile
    // archive doesn't ask it.
    let old = h.as_old_mut();
    old.name = [0; 100];
    old.name[..name.len()].copy_from_slice(name);
    h.set_entry_type(kind);
    h.set_size(size);
    h.set_mode(0o4777);
    h.set_mtime(1_700_000_000);
    h.set_cksum();
    h
}

fn tarball(entries: &[(&[u8], tar::EntryType, Vec<u8>)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, kind, data) in entries {
        let mut h = header(name, *kind, data.len() as u64);
        if *kind == tar::EntryType::Symlink {
            h.set_link_name("/etc/passwd").unwrap();
            h.set_cksum();
        }
        b.append(&h, &data[..]).unwrap();
    }
    b.into_inner().unwrap()
}

fn gz(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

fn sample_tar() -> (Vec<u8>, Vec<u8>) {
    let big = pattern(CHUNK * 2 + 17, 1);
    let t = tarball(&[
        (b"./docs/", tar::EntryType::Directory, vec![]),
        (b"./docs/a.txt", tar::EntryType::Regular, b"hello".to_vec()),
        (b"./big.bin", tar::EntryType::Regular, big.clone()),
        (b"../evil", tar::EntryType::Regular, b"x".to_vec()),
        (b"link", tar::EntryType::Symlink, vec![]),
        (b"docs/a.txt", tar::EntryType::Regular, b"again".to_vec()),
    ]);
    (t, big)
}

#[test]
fn a_tarball_in_each_compression_lists_and_reads() {
    let (t, big) = sample_tar();
    let xz = {
        let mut w = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
        w.write_all(&t).unwrap();
        w.finish().unwrap()
    };
    let zst = ruzstd::encoding::compress_to_vec(&t[..], ruzstd::encoding::CompressionLevel::Fastest);
    let bz = {
        let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        e.write_all(&t).unwrap();
        e.finish().unwrap()
    };
    for (bytes, want) in [(t.clone(), Format::Tar), (gz(&t), Format::TarGz), (xz, Format::TarXz), (zst, Format::TarZst), (bz, Format::TarBz2)] {
        let mut d = Decoder::default();
        assert_eq!(open(&mut d, &bytes), Ok(want));
        let (all, stopped, _) = list(&mut d);
        assert_eq!(stopped, None, "{want:?}");
        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["./docs/", "./docs/a.txt", "./big.bin", "../evil", "link", "docs/a.txt"], "{want:?}");
        assert_eq!(all[0].kind, Kind::Dir);
        assert_eq!(all[4].kind, Kind::Link, "listed, never extracted");
        assert_eq!(all[1].mode, 0o4777, "declared as is; the app masks it");
        assert_eq!(all[2].size, Some(big.len() as u64));
        // In order: one walk.
        assert_eq!(read(&mut d, 1).unwrap(), b"hello");
        assert_eq!(read(&mut d, 2).unwrap(), big, "{want:?}: chunks join up");
        assert_eq!(read(&mut d, 5).unwrap(), b"again");
        // Back again: a new walk.
        assert_eq!(read(&mut d, 1).unwrap(), b"hello");
    }
}

#[test]
fn the_names_the_decoder_lists_are_checked_by_the_app() {
    let (t, _) = sample_tar();
    let mut d = Decoder::default();
    open(&mut d, &t).unwrap();
    let (all, _, _) = list(&mut d);
    let verdicts: Vec<_> = all.iter().map(|e| parts(&e.name, false).map(|p| p.join("/"))).collect();
    assert_eq!(verdicts[1], Ok("docs/a.txt".into()));
    assert_eq!(verdicts[3], Err(Refused::Parent));
    assert_eq!(verdicts[5], Ok("docs/a.txt".into()), "a repeated name: the app makes `a 2.txt`");
}

#[test]
fn a_zip_lists_and_reads_in_any_order() {
    use zip::write::SimpleFileOptions;
    let big = pattern(CHUNK + 5, 2);
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opt = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(0o600);
    w.add_directory("dir/", opt).unwrap();
    w.start_file("dir/big.bin", opt).unwrap();
    w.write_all(&big).unwrap();
    w.start_file("Ünïcode.txt", opt).unwrap();
    w.write_all(b"u").unwrap();
    w.start_file("..\\evil.txt", opt.compression_method(zip::CompressionMethod::Stored)).unwrap();
    w.write_all(b"e").unwrap();
    let bytes = w.finish().unwrap().into_inner();
    let mut d = Decoder::default();
    assert_eq!(open(&mut d, &bytes), Ok(Format::Zip));
    let (all, stopped, _) = list(&mut d);
    assert_eq!(stopped, None);
    assert_eq!(all.len(), 4);
    assert_eq!(all[0].kind, Kind::Dir);
    assert_eq!(all[1].size, Some(big.len() as u64));
    assert!(all[1].crc32.is_some(), "the app checks the CRC itself");
    assert_eq!(all[2].name, "Ünïcode.txt");
    assert_eq!(parts(&all[3].name, true), Err(Refused::Parent), "a zip's backslash separates");
    assert_eq!(read(&mut d, 2).unwrap(), b"u");
    assert_eq!(read(&mut d, 1).unwrap(), big, "back to an earlier entry");
    assert_eq!(read(&mut d, 3).unwrap(), b"e");
}

#[test]
fn a_damaged_tarball_keeps_what_came_before_the_damage() {
    let t = tarball(&[
        (b"one", tar::EntryType::Regular, pattern(4000, 3)),
        (b"two", tar::EntryType::Regular, pattern(4000, 4)),
        (b"three", tar::EntryType::Regular, pattern(40_000, 5)),
    ]);
    // Cut in the middle of the third entry's bytes.
    let cut = &t[..512 * 2 + 4096 * 2 + 10_000];
    for bytes in [cut.to_vec(), gz(cut)] {
        let mut d = Decoder::default();
        open(&mut d, &bytes).unwrap();
        let (all, _stopped, _) = list(&mut d);
        assert!(all.len() >= 2, "the first two are listed");
        assert_eq!(read(&mut d, 0).unwrap(), pattern(4000, 3));
        let third = read(&mut d, 2);
        assert!(third.is_err(), "a cut entry is never handed over as whole: {:?}", third.map(|b| b.len()));
    }
    // A gzip cut short is damage the list says.
    let g = gz(&t);
    let mut d = Decoder::default();
    open(&mut d, &g[..g.len() / 2]).unwrap();
    let (_, stopped, _) = list(&mut d);
    assert!(stopped.is_some_and(|s| s.contains("damaged")), "the band says where it stopped");
}

#[test]
fn a_bomb_stops_at_the_budget() {
    let t = tarball(&[(b"zeros", tar::EntryType::Regular, vec![0; 8 << 20])]);
    let g = gz(&t);
    assert!(g.len() < 64 << 10);
    let mut d = Decoder::with_budget(1 << 20);
    open(&mut d, &g).unwrap();
    let (_, stopped, _) = list(&mut d);
    assert!(stopped.is_some_and(|s| s.contains("zip bomb")), "listing is held to the budget too (AR-L1)");
    let r = read(&mut d, 0);
    assert!(r.as_ref().is_err_and(|e| e.contains("zip bomb")), "{:?}", r.map(|b| b.len()));
    let mut d = Decoder::with_budget(16 << 20);
    open(&mut d, &g).unwrap();
    assert_eq!(read(&mut d, 0).unwrap().len(), 8 << 20, "under the budget it reads");
}

#[test]
fn lists_come_in_pages() {
    let many: Vec<(Vec<u8>, tar::EntryType, Vec<u8>)> = (0..PAGE + 10).map(|i| (format!("f{i}").into_bytes(), tar::EntryType::Regular, vec![])).collect();
    let refs: Vec<(&[u8], tar::EntryType, Vec<u8>)> = many.iter().map(|(n, k, d)| (&n[..], *k, d.clone())).collect();
    let mut d = Decoder::default();
    open(&mut d, &tarball(&refs)).unwrap();
    let (all, _, pages) = list(&mut d);
    assert_eq!(all.len(), PAGE + 10);
    assert_eq!(pages, 2);
    assert!(d.call(Ask::List { from: u32::MAX }, None).is_err());
}

#[test]
fn a_lone_compressed_file_is_one_nameless_entry() {
    let mut d = Decoder::default();
    assert_eq!(open(&mut d, &gz(b"just text")), Ok(Format::Gz));
    let (all, _, _) = list(&mut d);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].name, "");
    assert_eq!(read(&mut d, 0).unwrap(), b"just text");
    assert!(read(&mut d, 1).is_err());
}

#[test]
fn what_isn_t_an_archive_is_said() {
    let mut d = Decoder::default();
    assert!(open(&mut d, b"hello world").is_err_and(|e| e.contains("can't tell")));
    let mut d = Decoder::default();
    assert!(open(&mut d, b"Rar!\x1a\x07\x00").is_err_and(|e| e.contains("RAR")));
    let mut d = Decoder::default();
    assert!(d.call(Ask::Open, None).is_err(), "no descriptor");
    assert!(d.call(Ask::List { from: 0 }, None).is_err(), "nothing open");
    let mut d = Decoder::default();
    open(&mut d, &gz(b"a")).unwrap();
    assert!(d.call(Ask::Open, Some(file(&gz(b"b")))).is_err(), "one archive a session");
}

#[test]
fn a_shared_descriptor_offset_does_not_matter() {
    let (t, _) = sample_tar();
    let f = file(&t);
    // The caller's offset is at the end (it just wrote): pread ignores it.
    let mut d = Decoder::default();
    assert!(matches!(d.call(Ask::Open, Some(f)), Ok(Answer::Opened { format: Format::Tar })));
    assert_eq!(read(&mut d, 1).unwrap(), b"hello");
}

#[test]
fn long_names_pax_and_odd_bytes_are_read_and_huge_headers_stop_the_list() {
    // tar::Builder writes a GNU long name for a path past 100 bytes.
    let long = format!("{}/file.txt", "d".repeat(150));
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(2);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    b.append_data(&mut h, &long, &b"ok"[..]).unwrap();
    // A pax path record.
    let rec = b"22 path=pax/named.txt\n";
    let mut x = header(b"PaxHeader", tar::EntryType::XHeader, rec.len() as u64);
    x.set_cksum();
    b.append(&x, &rec[..]).unwrap();
    b.append(&header(b"short", tar::EntryType::Regular, 3), &b"pax"[..]).unwrap();
    // A Latin-1 name.
    b.append(&header(b"caf\xe9.txt", tar::EntryType::Regular, 1), &b"c"[..]).unwrap();
    let good = b.into_inner().unwrap();
    let mut d = Decoder::default();
    open(&mut d, &good).unwrap();
    let (all, stopped, _) = list(&mut d);
    assert_eq!(stopped, None);
    let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, [long.as_str(), "pax/named.txt", "caf%E9.txt"]);
    assert_eq!(parts(&all[2].name, false), Ok(vec!["caf%E9.txt"]), "shown escaped, not refused");
    assert_eq!(read(&mut d, 0).unwrap(), b"ok");
    assert_eq!(read(&mut d, 1).unwrap(), b"pax");

    // A long-name header that says it is 1 GiB: never read into memory.
    let mut huge = good[..good.len() - 1024].to_vec();
    let mut l = header(b"././@LongLink", tar::EntryType::GNULongName, 1 << 30);
    l.set_cksum();
    huge.extend_from_slice(l.as_bytes());
    huge.extend(std::iter::repeat_n(b'a', 4096));
    let mut d = Decoder::default();
    open(&mut d, &gz(&huge)).unwrap();
    let (all, stopped, _) = list(&mut d);
    assert_eq!(all.len(), 3, "what came before is kept");
    assert!(stopped.is_some_and(|s| s.contains("too large")));
}

#[test]
fn a_zip_with_something_before_it_is_still_a_zip() {
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.start_file("in.txt", SimpleFileOptions::default()).unwrap();
    w.write_all(b"inside").unwrap();
    let z = w.finish().unwrap().into_inner();
    let mut sfx = b"MZ pretend this is a program stub".repeat(10);
    sfx.extend_from_slice(&z);
    let mut d = Decoder::default();
    assert_eq!(open(&mut d, &sfx), Ok(Format::Zip));
    let (all, _, _) = list(&mut d);
    assert_eq!(all[0].name, "in.txt");
    assert_eq!(read(&mut d, 0).unwrap(), b"inside");
    let mut d = Decoder::default();
    assert!(open(&mut d, &[0u8; 2000]).is_err_and(|e| e.contains("can't tell")));
}

#[test]
fn restarts_share_one_budget() {
    let t = tarball(&[(b"a", tar::EntryType::Regular, vec![0; 600 << 10]), (b"b", tar::EntryType::Regular, vec![0; 10])]);
    let mut d = Decoder::with_budget(1 << 20);
    open(&mut d, &gz(&t)).unwrap();
    assert!(read(&mut d, 0).is_ok(), "one read fits");
    let again = read(&mut d, 0);
    assert!(again.is_err_and(|e| e.contains("zip bomb")), "going back doesn't get a fresh budget (A0-L1)");
}

#[test]
fn unknown_kinds_are_skipped_whole_and_sparse_files_are_marked() {
    let t = tarball(&[
        (b"dumpdir", tar::EntryType::new(b'D'), b"a\0b\0\0 and more bytes".to_vec()),
        (b"sparse", tar::EntryType::GNUSparse, vec![1; 700]),
        (b"after", tar::EntryType::Regular, b"fine".to_vec()),
    ]);
    let mut d = Decoder::default();
    open(&mut d, &t).unwrap();
    let (all, stopped, _) = list(&mut d);
    assert_eq!(stopped, None, "a D entry's bytes aren't read as a header");
    assert_eq!(all.iter().map(|e| (e.name.as_str(), e.kind)).collect::<Vec<_>>(), [("dumpdir", Kind::Other), ("sparse", Kind::Sparse), ("after", Kind::File)]);
    assert_eq!(read(&mut d, 2).unwrap(), b"fine");
}
