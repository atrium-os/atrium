//! Raw FFI bindings to libtessera_core.
//!
//! Subset that the Phase-2 tools (mkfs-tessera, tessera-debug) need
//! plus the long-standing error / hash bindings. Future phases will
//! grow this; for now it is hand-written rather than bindgen-generated
//! so the public surface stays explicit and reviewable.

#![allow(non_camel_case_types)]

use core::ffi::{c_int, c_void};

// Links the Rust decoders' C ABI (tessera_rs_*) that the core calls when built
// with -DTESSERA_RUST_DECODE; this keeps the dependency from being dropped.
#[doc(hidden)]
pub use tessera_decode::ffi as decode_ffi;

/* ── error codes ─────────────────────────────────────────────── */

pub type tessera_errno_t = c_int;

pub const TESSERA_OK:           tessera_errno_t =   0;
pub const TESSERA_EINVAL:       tessera_errno_t =  -1;
pub const TESSERA_ENOMEM:       tessera_errno_t =  -2;
pub const TESSERA_ENOTIMPL:     tessera_errno_t =  -3;
pub const TESSERA_EIO:          tessera_errno_t =  -4;
pub const TESSERA_ENOSPC:       tessera_errno_t =  -5;
pub const TESSERA_ENOENT:       tessera_errno_t =  -6;
pub const TESSERA_EEXIST:       tessera_errno_t =  -7;
pub const TESSERA_EBADMAGIC:    tessera_errno_t =  -8;
pub const TESSERA_EBADCRC:      tessera_errno_t =  -9;
pub const TESSERA_EBADHASH:     tessera_errno_t = -10;
pub const TESSERA_EBADVERSION:  tessera_errno_t = -11;
pub const TESSERA_EINCOMPAT:    tessera_errno_t = -12;
pub const TESSERA_ETOOBIG:      tessera_errno_t = -13;
pub const TESSERA_ECORRUPT:     tessera_errno_t = -14;

extern "C" {
    pub fn tessera_strerror(e: tessera_errno_t) -> *const core::ffi::c_char;

    /* SHA-256 (FreeBSD libmd, HW-accelerated where available). */
    pub fn tessera_sha256(data: *const u8, len: usize, out: *mut u8);
    pub fn tessera_content_hash(alg: u32, data: *const u8, len: usize, out: *mut u8);
    pub fn tessera_hash_equal(a: *const u8, b: *const u8) -> c_int;
    pub fn tessera_hash_is_null(h: *const u8) -> c_int;
}

/* ── block I/O vtable ────────────────────────────────────────── */

#[repr(C)]
pub struct tessera_block_io_t {
    pub read_block:  Option<extern "C" fn(*mut c_void, u64, *mut u8) -> c_int>,
    pub write_block: Option<extern "C" fn(*mut c_void, u64, *const u8) -> c_int>,
    pub alloc:       Option<extern "C" fn(*mut c_void, u64, *mut u64) -> c_int>,
    pub free:        Option<extern "C" fn(*mut c_void, u64, u64) -> c_int>,
    pub ctx:         *mut c_void,
    /* reader epoch hooks — optional, unused by userspace tools */
    pub reader_enter: Option<extern "C" fn(*mut c_void) -> u64>,
    pub reader_exit:  Option<extern "C" fn(*mut c_void, u64)>,
    pub root_published: Option<extern "C" fn(*mut c_void, u64)>,
}

/* ── volume layer ────────────────────────────────────────────── */

#[repr(C)]
pub struct tessera_volume_t {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct tessera_format_opts_t {
    pub total_sectors:        u64,
    pub journal_sectors:      u64,
    pub volume_uuid:          [u8; 16],
    pub seed_dirent_name:     *const u8,    /* NULL = no seed */
    pub seed_dirent_name_len: u16,
    pub seed_dirent_inode:    u64,
    pub seed_content_data:    *const u8,    /* NULL = empty file */
    pub seed_content_len:     usize,
    pub seed_chunk_size:      u32,          /* 0 = INLINE, >0 = CHUNK_LIST */
    pub hash_alg:             u32,          /* TESSERA_HASH_ALG_*: 0=sha256 1=blake3 */
    pub features:             u32,          /* TESSERA_FEATURE_BACKUP or 0 */
}

/* Repaired roots for tessera_volume_commit_roots. Field order MUST match
 * tessera_commit_roots_t in tessera/volume.h. Pass the volume's current
 * value for any root the repair did not move. */
#[repr(C)]
pub struct tessera_commit_roots_t {
    pub inode_root:         u64,
    pub pack_registry_root: u64,
    pub free_extent_root:   u64,
    pub quota_tree_root:    u64,
    pub snapshots_root:     u64,
    pub meta_reserve_bump:  u64,
    pub next_inode_no:      u64,
    pub blob_index_root:    u64,
    /// Deferred-dedup dead-extent tree. IGNORED unless the caller passes
    /// TESSERA_COMMIT_DEAD_EXTENT to commit_roots_ex — plain commit_roots
    /// preserves whatever the superblock already holds.
    pub dead_extent_root:   u64,
}

/// commit_roots_ex flag: set meta_reserve_bump exactly (permit lowering) —
/// for tessera-repack, which compacts the reserve and reclaims headroom.
pub const TESSERA_COMMIT_BUMP_EXACT: u32 = 0x1;

/// commit_roots_ex flag: apply `dead_extent_root`. Opt-in, so that every
/// caller written before the field existed keeps preserving the tree by
/// doing nothing. tessera-fsck --repair sets it to CLEAR a stale root.
pub const TESSERA_COMMIT_DEAD_EXTENT: u32 = 0x2;

/// commit_roots_ex flag: set TESSERA_FEATURE_UNLINKED_FLAG. tessera-fsck
/// --repair passes it once a complete pass has freed every nlink=0 orphan.
pub const TESSERA_COMMIT_FEATURE_UNLINKED: u32 = 0x4;
/// sb.feature_flags bit: every nlink=0 record carries TESSERA_INODE_FLAG_UNLINKED.
pub const TESSERA_FEATURE_UNLINKED_FLAG: u32 = 1 << 3;
/// Inode flag: last name removed, record kept until last close.
pub const TESSERA_INODE_FLAG_UNLINKED: u32 = 1 << 6;

/* ── B+tree ──────────────────────────────────────────────────── */

#[repr(C)]
pub struct tessera_btree_t        { _opaque: [u8; 0] }
#[repr(C)]
pub struct tessera_btree_cursor_t { _opaque: [u8; 0] }

/* tree kinds + fixed record sizes (format.h) */
pub const TESSERA_BTREE_KIND_INODE:    u8 = 0;
pub const TESSERA_BTREE_KIND_PACK_REG: u8 = 1;
pub const TESSERA_BTREE_KIND_FREE_EXT: u8 = 2;
/* ── The metadata-reserve tree table (generated) ───────────────── */

/// What `tessera-fsck --repair` may do about a root that no longer holds a
/// node of its own kind. Not a severity ranking — it answers whether clearing
/// the root is a recovery, a bounded loss, or the end of the filesystem.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StaleTier {
    /// Reconstructible from other on-disk state — a real repair.
    Rebuild,
    /// Bounded, nameable loss; the volume stays consistent and mountable.
    Clear,
    /// Clearing destroys the filesystem. Refuse and say why.
    Refuse,
}

/// One B-tree rooted in the superblock and allocated from the metadata
/// reserve. Rows come from `tessera/reserve_trees.h` via build.rs — the same
/// list the kmod's pinscan expands — so a tree added there is picked up by
/// every consumer at once. See docs/spec/tessera-reserve-trees.md.
#[derive(Clone, Copy, Debug)]
pub struct ReserveTree {
    /// Superblock field, e.g. "quota_tree_root". Also names the accessor
    /// `tessera_volume_<field>()`. A root of 0 means absent, not damaged.
    pub field: &'static str,
    pub kind: u8,
    pub ksz: u32,
    pub vsz: u32,
    pub tier: StaleTier,
    /// What the operator loses if this root is stale.
    pub consequence: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/reserve_trees.rs"));

/// Dead-extent log (sb.dead_extent_root, §20.2 / #114). Key = start_sector
/// BIG-endian (disk order), value = tessera_dead_extent_t (24 bytes).
pub const TESSERA_BTREE_KIND_DEAD_EXT: u8 = 6;
pub const TESSERA_BTREE_KIND_SNAPSHOT: u8 = 3;
pub const TESSERA_BTREE_KIND_QUOTA:    u8 = 4;
pub const TESSERA_BTREE_KIND_BLOB_INDEX: u8 = 5;   /* key=32 hash, val=16 pack_id */
pub const TESSERA_BLOB_INDEX_KEY_SIZE: u32 = 32;
pub const TESSERA_BLOB_INDEX_VAL_SIZE: u32 = 16;

pub const TESSERA_INODE_RECORD_SIZE:   u32 = 144;
pub const TESSERA_REGISTRY_ENTRY_SIZE: u32 = 64;
/// Snapshot record (format.h): key is the 8-byte BIG-endian generation.
pub const TESSERA_SNAPSHOT_RECORD_SIZE: u32 = 64;

pub const TESSERA_INODE_ROOT_DIR:      u32 = 2;

pub const TESSERA_REGISTRY_FLAG_SEALED:       u32 = 1 << 0;
pub const TESSERA_REGISTRY_FLAG_RETIRING:     u32 = 1 << 1;
pub const TESSERA_REGISTRY_FLAG_MULTI_EXTENT: u32 = 1 << 2;
pub const TESSERA_REGISTRY_FLAG_KEY_GROUP:    u32 = 1 << 3;
pub const TESSERA_QUOTA_GROUP_PREFIX:         u8  = 0xFF;

extern "C" {
    pub fn tessera_btree_create(io: *const tessera_block_io_t,
                                 tree_kind:  u8,
                                 key_size:   u32,
                                 value_size: u32,
                                 out_root_sector: *mut u64)
                                 -> *mut tessera_btree_t;
    pub fn tessera_btree_open  (io: *const tessera_block_io_t,
                                 root_sector: u64,
                                 tree_kind:   u8,
                                 key_size:    u32,
                                 value_size:  u32) -> *mut tessera_btree_t;
    pub fn tessera_btree_close (t: *mut tessera_btree_t);

    pub fn tessera_btree_get   (t: *mut tessera_btree_t,
                                 key: *const u8, out_value: *mut u8) -> c_int;
    pub fn tessera_btree_put   (t: *mut tessera_btree_t,
                                 key: *const u8, value: *const u8,
                                 out_new_root: *mut u64) -> c_int;
    /// Bulk insert `n` already-key-sorted (key,value) pairs (keys packed
    /// contiguously, then values), building bottom-up with minimal node churn.
    pub fn tessera_btree_put_sorted_batch(t: *mut tessera_btree_t,
                                 keys: *const u8, values: *const u8, n: u32,
                                 out_new_root: *mut u64) -> c_int;
    pub fn tessera_btree_delete(t: *mut tessera_btree_t,
                                 key: *const u8,
                                 out_new_root: *mut u64) -> c_int;

    pub fn tessera_btree_seek_first(t: *mut tessera_btree_t)
                                     -> *mut tessera_btree_cursor_t;
    pub fn tessera_btree_cursor_get (c: *mut tessera_btree_cursor_t,
                                      out_key: *mut u8,
                                      out_value: *mut u8) -> c_int;
    pub fn tessera_btree_cursor_next(c: *mut tessera_btree_cursor_t) -> c_int;
    pub fn tessera_btree_cursor_free(c: *mut tessera_btree_cursor_t);

    /* ★ #102: why the most recent node load failed. seek_first() returns
     * NULL both for "the tree is empty" and for "the root sector is not
     * this tree any more", and those need opposite handling: the first is
     * normal, the second is a destroyed snapshot that fsck must report.
     * See TesseraBtreeFail. */
    pub fn tessera_btree_last_fail(t: *const tessera_btree_t,
                                    out_sector: *mut u64,
                                    out_found_kind: *mut u8) -> c_int;

    /* Visit every node sector of the tree (internal + leaf). Used by
     * tessera-repack to compute the live node-set before compacting. */
    pub fn tessera_btree_walk_nodes(t: *mut tessera_btree_t,
                                     cb: tessera_btree_node_visitor_t,
                                     ctx: *mut c_void) -> c_int;
}

/// Node visitor for tessera_btree_walk_nodes: called once per node sector.
/// Return 0 to continue, non-zero to abort the walk.
pub type tessera_btree_node_visitor_t =
    Option<unsafe extern "C" fn(ctx: *mut c_void, sector: u64) -> c_int>;

/* ── pack files ──────────────────────────────────────────────── */

pub const TESSERA_BLOB_FLAG_MANIFEST: u32 = 1 << 0;
pub const TESSERA_BLOB_FLAG_CHUNK:    u32 = 1 << 1;

#[repr(C)]
pub struct tessera_pack_builder_t { _opaque: [u8; 0] }
#[repr(C)]
pub struct tessera_pack_reader_t  { _opaque: [u8; 0] }

extern "C" {
    pub fn tessera_pack_begin(pack_kind: u32,
                               pack_id: *const u8,
                               creator_tx_id: u64) -> *mut tessera_pack_builder_t;
    pub fn tessera_pack_add_blob(b: *mut tessera_pack_builder_t,
                                  blob_hash: *const u8,
                                  bytes: *const u8, len: u32,
                                  flags: u32) -> c_int;
    pub fn tessera_pack_finalize(b: *mut tessera_pack_builder_t,
                                  out_buf: *mut u8, buf_len: usize,
                                  out_size: *mut usize) -> c_int;
    pub fn tessera_pack_free(b: *mut tessera_pack_builder_t);

    pub fn tessera_pack_open(data: *const u8, len: usize)
                              -> *mut tessera_pack_reader_t;
    pub fn tessera_pack_blob_count(r: *const tessera_pack_reader_t) -> u32;
    pub fn tessera_pack_blob_hash_at(r: *const tessera_pack_reader_t,
                                      index: u32, out: *mut u8) -> c_int;
    pub fn tessera_pack_lookup(r: *const tessera_pack_reader_t,
                                blob_hash: *const u8,
                                out_bytes: *mut *const u8,
                                out_len: *mut u32) -> c_int;
    pub fn tessera_pack_close(r: *mut tessera_pack_reader_t);
}

/* ── content-defined chunking ────────────────────────────────── */

#[repr(C)]
pub struct tessera_cdc_params_t {
    pub avg_chunk: u32,
    pub min_chunk: u32,
    pub max_chunk: u32,
}

extern "C" {
    pub static tessera_cdc_default_params: tessera_cdc_params_t;

    pub fn tessera_cdc_split(data: *const u8, len: usize,
                              params: *const tessera_cdc_params_t,
                              out_boundaries: *mut usize,
                              cap: usize, n_out: *mut usize) -> c_int;
}

/* ── manifests ───────────────────────────────────────────────── */

pub type tessera_manifest_kind_t = c_int;
pub const TESSERA_MFT_INLINE:          tessera_manifest_kind_t = 1;
pub const TESSERA_MFT_CHUNK_LIST:      tessera_manifest_kind_t = 2;
pub const TESSERA_MFT_CHUNK_TREE:      tessera_manifest_kind_t = 3;
pub const TESSERA_MFT_DIRECTORY:       tessera_manifest_kind_t = 4;
pub const TESSERA_MFT_SYMLINK:         tessera_manifest_kind_t = 5;
pub const TESSERA_MFT_XATTR_STORE:     tessera_manifest_kind_t = 6;
pub const TESSERA_MFT_GC_ROOT_LIST:    tessera_manifest_kind_t = 7;
pub const TESSERA_MFT_DIRECTORY_2L:    tessera_manifest_kind_t = 8;
pub const TESSERA_MFT_DIRECTORY_BTREE: tessera_manifest_kind_t = 9;

#[repr(C)]
pub struct tessera_manifest_builder_t { _opaque: [u8; 0] }
#[repr(C)]
pub struct tessera_manifest_parser_t  { _opaque: [u8; 0] }

#[repr(C)]
pub struct tessera_chunk_record_t {
    pub chunk_hash:        [u8; 32],
    pub logical_offset:    u64,
    pub uncompressed_size: u32,
    pub flags:             u32,
}

#[repr(C)]
pub struct tessera_tree_record_t {
    pub child_manifest_hash: [u8; 32],
    pub logical_offset:      u64,
}

#[repr(C)]
pub struct tessera_dir_bucket_record_t {
    pub first_name_hash:      u64,
    pub bucket_manifest_hash: [u8; 32],
}

extern "C" {
    pub fn tessera_manifest_begin(kind: tessera_manifest_kind_t)
                                   -> *mut tessera_manifest_builder_t;
    /// Set the content-hash algorithm for the manifest being built so its
    /// finalized hash matches the volume's alg (0=sha256, 1=blake3).
    pub fn tessera_manifest_set_hash_alg(b: *mut tessera_manifest_builder_t,
                                          alg: u32) -> c_int;
    pub fn tessera_manifest_add_chunk(b: *mut tessera_manifest_builder_t,
                                       chunk_hash: *const u8,
                                       logical_offset: u64,
                                       size: u32, flags: u32) -> c_int;
    pub fn tessera_manifest_set_inline(b: *mut tessera_manifest_builder_t,
                                        data: *const u8, len: usize) -> c_int;
    /// Append a directory entry (flat DIRECTORY manifest). Entries are kept
    /// sorted by name internally. Used by fsck --repair to republish a
    /// directory without its dangling entries / with a lost+found link.
    pub fn tessera_manifest_add_dirent(b: *mut tessera_manifest_builder_t,
                                        child_inode: u64,
                                        name: *const core::ffi::c_char,
                                        name_len: usize) -> c_int;
    pub fn tessera_manifest_finalize(b: *mut tessera_manifest_builder_t,
                                      out_buf: *mut u8, buf_len: usize,
                                      out_size: *mut usize,
                                      out_hash: *mut u8) -> c_int;
    pub fn tessera_manifest_free(b: *mut tessera_manifest_builder_t);

    pub fn tessera_manifest_parse(data: *const u8, len: usize)
                                   -> *mut tessera_manifest_parser_t;
    pub fn tessera_manifest_parser_kind (p: *const tessera_manifest_parser_t)
                                          -> tessera_manifest_kind_t;
    pub fn tessera_manifest_parser_size (p: *const tessera_manifest_parser_t) -> u64;
    pub fn tessera_manifest_parser_count(p: *const tessera_manifest_parser_t) -> u32;
    pub fn tessera_manifest_chunk_at(p: *const tessera_manifest_parser_t,
                                      index: u32,
                                      out: *mut tessera_chunk_record_t) -> c_int;
    pub fn tessera_manifest_tree_at(p: *const tessera_manifest_parser_t,
                                     index: u32,
                                     out: *mut tessera_tree_record_t) -> c_int;
    pub fn tessera_manifest_dir_bucket_at(p: *const tessera_manifest_parser_t,
                                           index: u32,
                                           out: *mut tessera_dir_bucket_record_t)
                                           -> c_int;
    pub fn tessera_manifest_inline_data(p: *const tessera_manifest_parser_t,
                                         out_data: *mut *const u8,
                                         out_len: *mut usize) -> c_int;
    pub fn tessera_manifest_dir_btree_is_leaf(p: *const tessera_manifest_parser_t)
                                               -> c_int;
    pub fn tessera_manifest_dir_btree_inner_at(p: *const tessera_manifest_parser_t,
                                                idx: u32, out_child: *mut u8)
                                                -> c_int;
    pub fn tessera_manifest_dirent_at(p: *const tessera_manifest_parser_t, idx: u32,
                                       out_inode: *mut u64,
                                       out_name: *mut *const core::ffi::c_char,
                                       out_name_len: *mut u16) -> c_int;
    pub fn tessera_manifest_dir_btree_leaf_at(p: *const tessera_manifest_parser_t,
                                               idx: u32, out_inode: *mut u64,
                                               out_name: *mut *const core::ffi::c_char,
                                               out_name_len: *mut u16) -> c_int;
    pub fn tessera_manifest_parser_free(p: *mut tessera_manifest_parser_t);
}

/* ── extent allocator ────────────────────────────────────────── */

#[repr(C)]
pub struct tessera_extent_alloc_t { _opaque: [u8; 0] }

extern "C" {
    pub fn tessera_extent_open(io:   *const tessera_block_io_t,
                                root: u64) -> *mut tessera_extent_alloc_t;
    pub fn tessera_extent_close(a: *mut tessera_extent_alloc_t);
    pub fn tessera_extent_alloc(a: *mut tessera_extent_alloc_t,
                                 n: u64, out_start: *mut u64) -> c_int;
    pub fn tessera_extent_free(a: *mut tessera_extent_alloc_t,
                                start: u64, n: u64) -> c_int;
    pub fn tessera_extent_free_blocks      (a: *const tessera_extent_alloc_t) -> u64;
    pub fn tessera_extent_largest_free_run (a: *const tessera_extent_alloc_t) -> u64;
    pub fn tessera_extent_flush(a: *mut tessera_extent_alloc_t,
                                 out_root: *mut u64) -> c_int;
}

/* ── journal ─────────────────────────────────────────────────── */

pub type tessera_record_type_t = c_int;
pub const TESSERA_TX_BEGIN:         tessera_record_type_t = 1;
pub const TESSERA_TX_COMMIT:        tessera_record_type_t = 2;
pub const TESSERA_TX_ABORT:         tessera_record_type_t = 3;
pub const TESSERA_INODE_WRITE:      tessera_record_type_t = 4;
pub const TESSERA_INODE_FREE:       tessera_record_type_t = 5;
pub const TESSERA_MANIFEST_REPOINT: tessera_record_type_t = 6;
pub const TESSERA_DIR_INSERT:       tessera_record_type_t = 7;
pub const TESSERA_DIR_REMOVE:       tessera_record_type_t = 8;
pub const TESSERA_PACK_PUBLISH:     tessera_record_type_t = 9;
pub const TESSERA_PACK_RETIRE:      tessera_record_type_t = 10;

#[repr(C)]
pub struct tessera_journal_t { _opaque: [u8; 0] }

#[repr(C)]
pub struct tessera_record_header_t {
    pub magic:        [u8; 4],
    pub record_type:  u32,
    pub sequence:     u64,
    pub body_length:  u32,
    pub block_count:  u32,
    pub crc32_body:   u32,
    pub crc32_header: u32,
}

pub type tessera_replay_cb_t = extern "C" fn(
    ctx:  *mut c_void,
    hdr:  *const tessera_record_header_t,
    body: *const u8,
) -> c_int;

extern "C" {
    pub fn tessera_journal_format(io: *const tessera_block_io_t,
                                   start: u64, length: u64) -> c_int;
    pub fn tessera_journal_open(io: *const tessera_block_io_t,
                                 start: u64, length: u64)
                                 -> *mut tessera_journal_t;
    pub fn tessera_journal_close(j: *mut tessera_journal_t);

    pub fn tessera_journal_tx_begin(j: *mut tessera_journal_t,
                                     out_tx_id: *mut u64,
                                     reason_tag: *const u8) -> c_int;
    pub fn tessera_journal_append(j: *mut tessera_journal_t, tx_id: u64,
                                   record_type: tessera_record_type_t,
                                   body: *const u8, body_len: u32) -> c_int;
    pub fn tessera_journal_tx_commit(j: *mut tessera_journal_t,
                                      tx_id: u64) -> c_int;
    pub fn tessera_journal_tx_abort(j: *mut tessera_journal_t, tx_id: u64,
                                     reason: u32) -> c_int;
    pub fn tessera_journal_replay(j: *mut tessera_journal_t,
                                   cb: tessera_replay_cb_t,
                                   ctx: *mut c_void) -> c_int;
}

/* ── volume ──────────────────────────────────────────────────── */

extern "C" {
    pub fn tessera_volume_format(io:   *const tessera_block_io_t,
                                 opts: *const tessera_format_opts_t) -> c_int;

    pub fn tessera_volume_open(io:  *const tessera_block_io_t,
                               out: *mut *mut tessera_volume_t) -> c_int;

    pub fn tessera_volume_close(v: *mut tessera_volume_t);

    /// Offline-repair commit: override moved roots + bump generation, write
    /// both SB copies. See tessera/volume.h. Every structure the new roots
    /// reference must already be durable (open the device O_SYNC).
    pub fn tessera_volume_commit_roots(v: *mut tessera_volume_t,
                                       roots: *const tessera_commit_roots_t) -> c_int;

    /// As commit_roots, but `flags` selects bump semantics. With
    /// TESSERA_COMMIT_BUMP_EXACT the bump is set exactly (may LOWER) —
    /// for tessera-repack. Caller MUST have written the new trees to
    /// sectors the current committed SB does not reference.
    pub fn tessera_volume_commit_roots_ex(v: *mut tessera_volume_t,
                                          roots: *const tessera_commit_roots_t,
                                          flags: u32) -> c_int;

    pub fn tessera_volume_hash_alg(v: *const tessera_volume_t) -> u32;
    pub fn tessera_volume_total_sectors    (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_generation       (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_inode_root       (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_pack_registry_root(v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_free_extent_root (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_journal_start    (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_journal_length   (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_uuid             (v: *const tessera_volume_t) -> *const u8;

    /* v2 fields (added 2026-04-30). */
    pub fn tessera_volume_snapshots_root   (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_snapshots_gen    (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_meta_reserve_start (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_meta_reserve_length(v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_meta_reserve_bump  (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_pack_zone_start    (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_pack_zone_length   (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_encryption_flags   (v: *const tessera_volume_t) -> u16;
    pub fn tessera_volume_active_slot_count  (v: *const tessera_volume_t) -> u8;
    pub fn tessera_volume_quota_tree_root    (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_next_inode_no      (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_blob_index_root    (v: *const tessera_volume_t) -> u64;
    pub fn tessera_volume_feature_flags      (v: *const tessera_volume_t) -> u32;
    /// Root of the dead-extent log (§20.2 / #114). 0 = the volume has never
    /// taken a deferred duplicate append. Every extent it names is ALLOCATED
    /// but deliberately absent from the pack registry, so any checker that
    /// knows only the registry must consult this or it will call them leaked.
    pub fn tessera_volume_dead_extent_root   (v: *const tessera_volume_t) -> u64;
}

/// Reason the most recent `tessera_btree` node load failed (★ #102).
///
/// `KIND` is the load-bearing one: the sector holds a VALID btree node of a
/// DIFFERENT tree, which can only happen if it was freed and reused. For a
/// retained snapshot's root that means the snapshot is destroyed, not merely
/// unreadable.
pub mod btree_fail {
    pub const NONE: i32 = 0;
    pub const IO: i32 = 1;
    pub const HEADER: i32 = 2;
    pub const KIND: i32 = 3;
}

/* ── read-only path/content reader (tessera/reader.h) ────────── */

#[repr(C)]
pub struct tessera_reader_t {
    _opaque: [u8; 0],
}

pub type tessera_reader_entry_fn =
    extern "C" fn(ctx: *mut c_void, child: u64, name: *const core::ffi::c_char, nlen: u16) -> c_int;

extern "C" {
    pub fn tessera_reader_open(io: *const tessera_block_io_t) -> *mut tessera_reader_t;
    pub fn tessera_reader_close(rd: *mut tessera_reader_t);
    pub fn tessera_reader_root_ino(rd: *const tessera_reader_t) -> u32;
    pub fn tessera_reader_stat_ex(rd: *mut tessera_reader_t, ino: u32, out_mode: *mut u32,
                                  out_size: *mut u64, out_mtime_ns: *mut u64,
                                  out_ctime_ns: *mut u64, out_nlink: *mut u32) -> c_int;
    pub fn tessera_reader_pread(rd: *mut tessera_reader_t, ino: u32, off: u64,
                                buf: *mut c_void, len: usize, out_read: *mut usize) -> c_int;
    pub fn tessera_reader_foreach(rd: *mut tessera_reader_t, dir_ino: u32,
                                  f: tessera_reader_entry_fn, ctx: *mut c_void) -> c_int;
}

// ── sealed volumes (docs/spec/tessera-encryption.md; tessera/seal.h,
//    tessera/crypt.h, tessera/volume.h). The keys stay opaque here: the
//    tools reach them through tessera_volume_seal_keys_for and the
//    tessera_volume_open_* helpers.

/// Registry value of a sealed volume: the 64-byte entry, then the pack
/// front's 16-byte tag.
pub const TESSERA_REGISTRY_ENTRY_SIZE_SEALED: u32 = 80;
pub const TESSERA_SB_ROOT_TAGS: u8 = 7;
pub const TESSERA_SEAL_OVERHEAD: u32 = 40;
pub const TESSERA_AEAD96_AES_256_GCM: u32 = 1;
pub const TESSERA_AEAD96_CHACHA20_POLY1305: u32 = 2;

#[repr(C)]
pub struct tessera_seal_keys { _p: [u8; 0] }

/// tessera_crypt_backend_t (crypt.h), the primitives the C core's sealing
/// calls are built on.
#[repr(C)]
pub struct tessera_crypt_backend_t {
    pub aes256_ecb: Option<unsafe extern "C" fn(key: *const u8, input: *const u8,
        out: *mut u8, nblocks: usize) -> c_int>,
    pub aead96_seal: Option<unsafe extern "C" fn(alg: u32, key: *const u8,
        nonce: *const u8, aad: *const u8, aad_len: usize, pt: *const u8,
        len: usize, ct: *mut u8, tag: *mut u8) -> c_int>,
    pub aead96_open: Option<unsafe extern "C" fn(alg: u32, key: *const u8,
        nonce: *const u8, aad: *const u8, aad_len: usize, ct: *const u8,
        len: usize, tag: *const u8, pt: *mut u8) -> c_int>,
    pub random: Option<unsafe extern "C" fn(buf: *mut u8, len: usize)>,
}

extern "C" {
    pub fn tessera_crypt_set_backend(be: *const tessera_crypt_backend_t);

    pub fn tessera_volume_seal_keys_for(io: *const tessera_block_io_t,
        vk: *const u8, err: *mut c_int) -> *mut tessera_seal_keys;
    pub fn tessera_seal_keys_make(suite: u32, vk: *const u8, uuid: *const u8,
        key_id: *const u8, err: *mut c_int) -> *mut tessera_seal_keys;
    pub fn tessera_volume_format_sealed_opts(io: *const tessera_block_io_t,
        opts: *const tessera_format_opts_t, seal: *const tessera_seal_keys,
        extra_incompat_flags: u32) -> c_int;
    pub fn tessera_volume_seal_keys_free(k: *mut tessera_seal_keys);
    pub fn tessera_volume_open_sealed(io: *const tessera_block_io_t,
        seal: *const tessera_seal_keys, out: *mut *mut tessera_volume_t) -> c_int;
    pub fn tessera_volume_is_sealed(v: *const tessera_volume_t) -> c_int;
    pub fn tessera_volume_root_tag(v: *const tessera_volume_t, tree_kind: u8,
        out: *mut u8) -> c_int;
    pub fn tessera_volume_open_pack_front(k: *const tessera_seal_keys,
        tag: *const u8, pack: *mut u8, len: usize) -> c_int;
    pub fn tessera_volume_open_blob(k: *const tessera_seal_keys, id: *const u8,
        input: *const u8, len: usize, pt: *mut u8) -> c_int;
    pub fn tessera_volume_keyed_id(k: *const tessera_seal_keys, hash_alg: u32,
        data: *const u8, len: usize, out: *mut u8) -> c_int;
    pub fn tessera_pack_sealed_prelude(sector0: *const u8, len: usize,
        out_key_group: *mut u64, out_front_len: *mut u32) -> c_int;
    pub fn tessera_btree_open_sealed(io: *const tessera_block_io_t,
        seal: *const tessera_seal_keys, root_sector: u64, root_tag: *const u8,
        tree_kind: u8, key_size: u32, value_size: u32) -> *mut tessera_btree_t;
}
