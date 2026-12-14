//! Kani bounded-verification harnesses for `tessera-decode`.
//!
//! Each harness checks panic-freedom, overflow-freedom, and bounds/geometry
//! invariants on the safe on-disk decoders using small symbolic buffers so
//! CBMC finishes quickly.

use crate::btree::{self, Shape};
use crate::codec::{
    self, BLOB_DESCRIPTOR_SIZE, BTREE_NODE_HEADER_SIZE, MANIFEST_HEADER_SIZE, RECORD_HEADER_SIZE,
    SECTOR, off,
};
use crate::journal;
use crate::le::{u32_at, u64_at, u8_at};
use crate::manifest::{self, Manifest};
use crate::pack::{self, Geometry};

#[kani::proof]
fn prove_codec_headers_no_panic() {
    let btree_hdr: [u8; BTREE_NODE_HEADER_SIZE] = kani::any();
    let _ = codec::btree_node_header(&btree_hdr);

    let rec_hdr: [u8; RECORD_HEADER_SIZE] = kani::any();
    let _ = codec::record_header(&rec_hdr);

    let mft_hdr: [u8; MANIFEST_HEADER_SIZE] = kani::any();
    let _ = codec::manifest_header(&mft_hdr);

    let blob_desc: [u8; BLOB_DESCRIPTOR_SIZE] = kani::any();
    let _ = codec::blob_descriptor(&blob_desc);

    let sb: [u8; SECTOR] = kani::any();
    let device_sectors: u64 = kani::any();
    if let Ok((lo, hi)) = codec::superblock_layout(&sb, device_sectors) {
        assert!(lo <= hi);
        if device_sectors != 0 {
            assert!(hi <= device_sectors);
        }
        // Pack zone never overlaps superblock copies (sectors 0..2).
        assert!(lo >= 2);
    }
}

#[kani::proof]
fn prove_btree_node_fields_bounds() {
    let hdr: [u8; BTREE_NODE_HEADER_SIZE] = kani::any();
    let shape = Shape {
        tree_kind: kani::any(),
        key_size: kani::any(),
        value_size: kani::any(),
        inner_value_size: kani::any(),
        leaf_fanout: kani::any(),
        inner_fanout: kani::any(),
    };

    if let Ok(()) = btree::node_fields(&hdr, &shape) {
        let node_kind = u8_at(&hdr, off::BH_NODE_KIND).unwrap();
        let tree_kind = u8_at(&hdr, off::BH_TREE_KIND).unwrap();
        let entry_count = u32_at(&hdr, off::BH_ENTRY_COUNT).unwrap();
        let ks = u32_at(&hdr, off::BH_KEY_SIZE).unwrap();
        let vs = u32_at(&hdr, off::BH_VALUE_SIZE).unwrap();

        assert_eq!(tree_kind, shape.tree_kind);
        let cap = if node_kind == 0 { shape.leaf_fanout } else { shape.inner_fanout };
        assert!(entry_count <= cap);
        let want_vs = if node_kind == 0 { shape.value_size } else { shape.inner_value_size };
        assert!(ks == 0 || ks == shape.key_size);
        assert!(vs == 0 || vs == want_vs);
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn prove_btree_search_bounded_no_panic() {
    let block: [u8; 80] = kani::any();
    let key: [u8; 4] = kani::any();
    let entry_count: u32 = kani::any();
    let key_size: u32 = kani::any();
    let entry_size: u32 = kani::any();
    kani::assume(entry_count <= 4);
    kani::assume(key_size <= 4);
    kani::assume(entry_size <= 8);
    let key_len: usize = kani::any();
    kani::assume(key_len <= key.len());

    let (idx, exact) = btree::search(&block, entry_count, key_size, entry_size, &key[..key_len]);
    assert!(idx >= -1);
    assert!(idx < entry_count as i32 || entry_count == 0 && idx == -1);
    if exact {
        assert!(idx >= 0);
    }
}

#[kani::proof]
#[kani::unwind(8)]
fn prove_journal_and_pack_no_panic() {
    // Journal geometry & ring advance.
    let body_len: u32 = kani::any();
    let payload: u32 = kani::any();
    let sec = journal::sectors_for(body_len);
    assert!(sec >= 1);
    let sec_p = journal::sectors_for_payload(body_len, payload);
    assert!(sec_p >= 1);

    let blk_idx: u64 = kani::any();
    let bc: u32 = kani::any();
    let cap: u64 = kani::any();
    let next = journal::advance(blk_idx, bc, cap);
    if cap == 0 {
        assert_eq!(next, 1);
    } else {
        assert!(next >= 1 && next <= cap);
    }

    // Journal record check on a sector (header CRC hashes 28 bytes).
    let jblk: [u8; SECTOR] = kani::any();
    if journal::record_check_payload(&jblk, cap, payload).is_ok() {
        assert!(payload >= RECORD_HEADER_SIZE as u32 && payload <= SECTOR as u32);
        let bl = u32_at(&jblk, off::RH_BODY_LENGTH).unwrap();
        assert!(bl <= journal::MAX_BODY);
    }
}

#[kani::proof]
#[kani::unwind(34)]
fn prove_pack_index_no_panic() {
    // Pack index_find and blob_hash_at on a bounded single-entry slice.
    let idx_buf: [u8; 48] = kani::any();
    let hash: [u8; codec::HASH_SIZE] = kani::any();
    let g = Geometry {
        index_off: 0,
        bloom_off: 0,
        bloom_bytes: 0,
        data_off: kani::any(),
        data_len: kani::any(),
        blob_count: kani::any(),
        k_hashes: 0,
    };
    kani::assume(g.blob_count <= 1);
    if let Ok((off, dsize)) = pack::index_find(&idx_buf, &g, &hash) {
        assert!(off >= g.data_off);
        let doff = off - g.data_off;
        assert!(doff <= g.data_len);
        assert!(BLOB_DESCRIPTOR_SIZE as u64 + u64::from(dsize) <= g.data_len - doff);
    }
    let _ = pack::blob_hash_at(&idx_buf, &g, kani::any());
}

#[kani::proof]
#[kani::unwind(4)]
fn prove_pack_bloom_no_panic() {
    let data: [u8; 32] = kani::any();
    let hash: [u8; codec::HASH_SIZE] = kani::any();
    let g = Geometry {
        index_off: 0,
        bloom_off: kani::any(),
        bloom_bytes: kani::any(),
        data_off: 0,
        data_len: 0,
        blob_count: 0,
        k_hashes: kani::any(),
    };
    kani::assume(g.bloom_bytes <= 16);
    kani::assume(g.k_hashes <= 2);
    let _ = pack::bloom_might_contain(&data, &g, &hash);
}

#[kani::proof]
#[kani::unwind(14)]
fn prove_pack_header_no_panic() {
    // Pack geometry from header (CRC hashes 88 bytes).
    let phdr: [u8; SECTOR] = kani::any();
    let pack_len: u64 = kani::any();
    if let Ok(g) = pack::geom_from_header(&phdr, pack_len) {
        let total = u64_at(&phdr, off::PH_TOTAL_PACK_BYTES).unwrap();
        assert!(total >= (SECTOR * 2) as u64 && total <= pack_len);
        assert_eq!(g.index_off, SECTOR as u64);
        assert!(g.bloom_off >= g.index_off);
        assert!(g.bloom_off + g.bloom_bytes <= total - SECTOR as u64);
        assert!(g.data_off + g.data_len <= total - SECTOR as u64);
    }
}

#[kani::proof]
#[kani::unwind(12)]
fn prove_manifest_no_panic() {
    let mft_buf: [u8; 128] = kani::any();
    let mft_len: usize = kani::any();
    kani::assume(mft_len <= mft_buf.len());
    let mft_slice = &mft_buf[..mft_len];
    let _ = Manifest::parse(mft_slice);
    if let Ok(node) = manifest::dir_btree_node(mft_slice) {
        if !node.leaf {
            assert!(node.count >= 1);
        }
    }
}
