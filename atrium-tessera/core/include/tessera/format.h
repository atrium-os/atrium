/*
 * tessera/format.h — on-disk struct definitions.
 *
 * Mirrors tessera-fs.md exactly. Field layout is normative; do not
 * reorder, resize, or pad without bumping the format version. All
 * multi-byte integers are little-endian.
 *
 * Structs marked TESSERA_PACKED have no implicit padding and are
 * compiled with __attribute__((packed)) (or #pragma pack equivalent).
 * Static_asserts at the end of this file verify their sizes match
 * the spec.
 */

#ifndef TESSERA_FORMAT_H_
#define TESSERA_FORMAT_H_

#ifdef _KERNEL
#  include <sys/types.h>
#else
#  include <stdint.h>
#  include <stddef.h>
#endif

#ifdef __cplusplus
extern "C" {
#endif

#if defined(__GNUC__) || defined(__clang__)
#  define TESSERA_PACKED __attribute__((packed))
#else
#  error "tessera-core requires a compiler with __attribute__((packed))"
#endif

/* ── Constants ───────────────────────────────────────────────────── */

#define TESSERA_SECTOR_SIZE          4096u
#define TESSERA_HASH_SIZE              32u    /* SHA-256 = 32 bytes */
#define TESSERA_PATH_NAME_MAX         255u    /* per dir entry */
#define TESSERA_XATTR_INLINE_MAX     4096u
#define TESSERA_XATTR_NAME_MAX        255u
#define TESSERA_TREE_FANOUT_MAX       256u    /* manifest tree */
#define TESSERA_PIN_NAME_MAX          127u    /* GC-root name */
#define TESSERA_INODE_RECORD_SIZE     144u
#define TESSERA_PACK_INDEX_ENTRY_SIZE  48u
#define TESSERA_REGISTRY_ENTRY_SIZE    64u
/* Sealed volumes (tessera-encryption.md §5.5): the entry, then the tag of
 * the pack's sealed front matter. */
#define TESSERA_REGISTRY_ENTRY_SIZE_SEALED  80u
#define TESSERA_EXTENT_ENTRY_SIZE      16u
#define TESSERA_QUOTA_DOMAIN_SIZE     128u    /* per-directory-tree quota record */
/* ★ These four exist so codec.h can stop writing bare literals for its output
 * buffers. A prototype's `uint8_t out[32]` is not checked by C — it decays to a
 * pointer — so when the record header and the btree node header grew from 32 to
 * 64 bytes, both prototypes kept saying 32 and nothing complained. A caller that
 * believed the header and allocated 32 bytes got a 32-byte overflow; the
 * codec test did exactly that, and it took ASAN to notice. The static
 * assertions below now tie each constant to its struct, so a size change breaks
 * the build instead of the caller. */
#define TESSERA_RECORD_HEADER_SIZE      64u    /* journal record header */
#define TESSERA_BTREE_NODE_HEADER_SIZE  64u    /* B+tree node header; entries follow */
#define TESSERA_MANIFEST_HEADER_SIZE    32u
#define TESSERA_BLOB_DESCRIPTOR_SIZE    16u

#define TESSERA_INODE_NULL              0u
#define TESSERA_INODE_GC_ROOT_ANCHOR    1u
#define TESSERA_INODE_ROOT_DIR          2u
#define TESSERA_INODE_FIRST_USER        3u

/* ── Hash ────────────────────────────────────────────────────────── */

typedef uint8_t tessera_hash_t[TESSERA_HASH_SIZE];

/* Content-hash algorithm, recorded per volume in sb.hash_alg. All
 * content addressing (chunk hashes, manifest hashes) on a volume uses
 * this one algorithm; it is chosen at mkfs and never changes. SHA256=0
 * so pre-hash_alg volumes (zeroed field) decode correctly. Any value
 * other than SHA256 must be accompanied by TESSERA_INCOMPAT_HASH_ALG
 * so older implementations refuse the mount instead of mis-hashing.
 *
 * Note: tessera_dir_name_hash() is a key derivation (directory btree
 * keys), NOT content addressing — it stays SHA-256 on every volume
 * regardless of hash_alg.
 */
#define TESSERA_HASH_ALG_SHA256      0u
#define TESSERA_HASH_ALG_BLAKE3_256  1u   /* portable, no-FPU kernel path */
#define TESSERA_HASH_ALG_ASCON_256   2u   /* reserved: Karythra K16 CAS */

/* sb.incompat_flags bits — mount must refuse any bit it doesn't know. */
#define TESSERA_INCOMPAT_HASH_ALG    (1u << 0)  /* hash_alg != SHA256 */
/* Sealed volume (tessera-encryption.md §5.2): every metadata block, pack
 * and blob is an AEAD-sealed unit; the superblock is HMAC'd. */
#define TESSERA_INCOMPAT_SEALED      (1u << 1)
/* The volume has key groups (encrypted domains, §5.4–§5.5). */
#define TESSERA_INCOMPAT_KEY_GROUPS  (1u << 2)

/* Sealed volumes (tessera-encryption.md §5.3): a sealed 4 KiB metadata
 * block is payload[4056] | nonce[24] | tag[16]. */
#define TESSERA_SEALED_TRAILER        40u
#define TESSERA_SEALED_BLOCK_PAYLOAD  (TESSERA_SECTOR_SIZE - TESSERA_SEALED_TRAILER)
#define TESSERA_SB_ROOT_TAGS          7u    /* tree kinds 0..6 */
#define TESSERA_SB_SEALED_STATS_SIZE  128u

/* ── Magic strings ───────────────────────────────────────────────── */

#define TESSERA_MAGIC_SUPERBLOCK   "TESSERA1"
#define TESSERA_MAGIC_JOURNAL      "TJOURNAL"
#define TESSERA_MAGIC_TXR          "TXR\0"
#define TESSERA_MAGIC_PACK         "TPACK\0\0\0"
#define TESSERA_MAGIC_PACK_END     "TPACKEND"
#define TESSERA_MAGIC_BLOB         "TBLB"
#define TESSERA_MAGIC_MANIFEST     "TMFT"
#define TESSERA_MAGIC_BTREE_NODE   "TBTR"
#define TESSERA_MAGIC_DIFF         "TESSDIFF"
#define TESSERA_MAGIC_DIFF_END     "TDIFFEND"

/* ── Encryption key slot (256 bytes, embedded in SB) ──────────────
 *
 * Each slot is one independent way to recover the volume key. The
 * SB holds 8 slots; any unlock method that succeeds yields the
 * same 32-byte volume key, which then drives AES-XTS encryption of
 * every on-disk sector.
 *
 * Slot types (parallel to LUKS2 / FileVault / BitLocker):
 *   1 = passphrase  (KDF over user passphrase → KEK → unwrap)
 *   2 = TPM2        (TPM unseals an object with policy_digest →
 *                    KEK → unwrap; PCR-bound for measured boot)
 *   3 = recovery    (KDF over a long random string printed at
 *                    format time; for "I lost my password")
 *   4 = FIDO2       (hmac-secret extension on a registered
 *                    credential → KEK → unwrap)
 *   5 = PKCS#11     (smart-card / HSM)
 *   6 = keyfile     (raw bytes from a file on disk / USB stick)
 *   7 = Arca        (tessera-encryption.md §5.2: no wrapped key; the
 *                    key lives in a machine's Arca. credential_id holds
 *                    the key id, wrapped_key[0..32] the key check)
 *
 * tessera-encryption.md uses only 7 and 3 (recovery code, Argon2id).
 * Types 1, 2, 4, 5, 6 stay reserved: Arca mixes the TPM and FIDO2 in.
 *
 * All slots share the same wrap format: XChaCha20-Poly1305 over
 * the 32-byte volume key, layout = nonce(24) + ct(32) + tag(16) +
 * reserved(8) = 80 bytes.
 */
typedef struct TESSERA_PACKED {
	uint8_t   slot_type;                 /* see enum above; 0 = unused */
	uint8_t   kdf_algorithm;             /* 0=none, 1=Argon2id, 2=PBKDF2-SHA256 */
	uint16_t  flags;                     /* bit 0 = primary slot */
	uint32_t  kdf_iterations;
	uint8_t   kdf_salt[16];
	uint8_t   wrapped_key[80];           /* XChaCha20-Poly1305 wrapped vol key */
	uint8_t   tpm_pcr_mask[8];           /* TPM2 slots: which PCRs to bind */
	uint8_t   tpm_policy_digest[32];     /* TPM2 slots: expected policy hash */
	uint8_t   credential_id[16];         /* FIDO2 / PKCS#11 ref */
	uint8_t   reserved[96];              /* future slot types */
} tessera_key_slot_t;

#define TESSERA_KEY_SLOT_RECOVERY  3u
/* The person's recovery key (backup.md §15 B4b): the volume key sealed to
 * the recovery public key by arcad, which alone reads it; the kernel only
 * stores it, under the superblock HMAC (TESSERA_IOC_SET_RK_SLOT). */
#define TESSERA_KEY_SLOT_RECOVERY_KEY 4u
#define TESSERA_KEY_SLOT_ARCA      7u

/* ── Superblock (4096 bytes) ─────────────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint8_t   magic[8];                  /* "TESSERA1" */
	uint32_t  version_major;             /* 1 */
	uint32_t  version_minor;
	uint32_t  feature_flags;
	uint32_t  incompat_flags;
	uint64_t  generation;
	uint8_t   volume_uuid[16];
	uint64_t  total_sectors;
	uint32_t  sector_size;               /* 4096 */
	uint32_t  reserved_a;
	uint64_t  journal_start;
	uint64_t  journal_length;
	uint64_t  inode_root;
	uint64_t  inode_root_generation;
	uint64_t  pack_registry_root;
	uint64_t  pack_registry_gen;
	uint64_t  free_extent_root;
	uint64_t  free_extent_gen;
	uint64_t  pack_zone_start;
	uint64_t  pack_zone_length;
	uint64_t  next_inode_no;
	uint64_t  total_blob_count;
	uint64_t  total_pack_count;
	uint64_t  format_time;
	uint64_t  last_mount_time;
	uint64_t  meta_reserve_start;        /* sector of metadata reserve   */
	uint64_t  meta_reserve_length;       /* sectors                       */
	uint64_t  meta_reserve_bump;         /* next free sector in reserve  */
	/* Snapshots tree — reserved by v1 for v2's time-machine feature.
	 * v1 mkfs initialises snapshots_root=0 (uninitialised); v1 kmod
	 * never writes either field. v2 will allocate the tree and
	 * have commit_sb append a snapshot record per commit. Wiring
	 * the format slot now avoids an on-disk migration when v2 lands. */
	uint64_t  snapshots_root;
	uint64_t  snapshots_gen;
	/* Quota (tessera-quotas.md §4.3). Per-directory-tree quota domains:
	 * `next_quota_domain_id` is the monotonic allocator (0 until the first
	 * domain); `quota_features` is a bitmask (bit 0 = logical-bytes quota,
	 * V1) so the machinery can evolve without a format-version bump. Placed
	 * here (before crc32) so both are CRC-covered. 8-byte aligned after
	 * snapshots_gen. */
	uint64_t  next_quota_domain_id;
	uint64_t  quota_features;
	/* Root sector + generation of the quota-domain B+tree (key = domain_id
	 * u64, value = tessera_quota_domain_t). 0 until the first domain is
	 * created (mkfs may leave it empty; the kmod lazily creates the tree on
	 * first domain). Separate tree (not the inode tree) because the value
	 * size differs (128 vs 144). */
	uint64_t  quota_tree_root;
	uint64_t  quota_tree_gen;
	/* Encryption (docs/spec/tessera-encryption.md §5.2). Zero on every
	 * volume made before it; the old "AES-XTS" / "convergent" meanings
	 * were never written by anything and are retired. */
	uint16_t  encryption_flags;          /* TESSERA_ENC_* */
	uint8_t   active_slot_count;         /* number of populated slots */
	uint8_t   enc_suite;                 /* TESSERA_SUITE_* (crypt.h);
	                                        0 = not sealed */
	uint32_t  reserved_e1;
	uint8_t   master_key_id[16];         /* sealed: the volume key's id */
	tessera_key_slot_t  key_slots[8];    /* 8 × 256 = 2 KiB */
	uint32_t  last_unmount_clean;
	/* Content-hash algorithm (TESSERA_HASH_ALG_*). 0 = SHA-256, which is
	 * also what every pre-hash_alg volume's zeroed slack decodes to — no
	 * migration. Non-zero requires TESSERA_INCOMPAT_HASH_ALG in
	 * incompat_flags. */
	uint32_t  hash_alg;
	/* Blob→pack acceleration index root (TESSERA_BTREE_KIND_BLOB_INDEX).
	 * 0 = absent (pre-index volumes, and the default) → consumers scan.
	 * Carved from the trailing slack, so all preceding field offsets are
	 * unchanged and old volumes decode this as 0 (no migration). */
	uint64_t  blob_index_root;
	uint64_t  blob_index_gen;
	/* Dead-extent log root (TESSERA_BTREE_KIND_DEAD_EXT). Extents that are
	 * allocated and durably written but deliberately NOT referenced by the
	 * pack registry — the losing copy of a `deferred`-policy duplicate
	 * append (tessera-fs.md §20.2). They cannot be freed at write time
	 * (that hands the free-space delta straight back to the dedup existence
	 * oracle this exists to close) and they cannot be left implicit: GC
	 * pass 2 enumerates candidates from the pack registry, so an extent in
	 * no registry entry is invisible to it and would leak permanently.
	 * So they are recorded here and drained by GC.
	 *
	 * Key = start_sector (u64 big-endian, so the tree is in disk order),
	 * value = tessera_dead_extent_t. 0 = absent (every pre-existing volume,
	 * and any volume that has never taken a deferred append) → nothing to
	 * drain. Carved from the trailing slack like blob_index_root above, so
	 * preceding offsets are unchanged and old volumes decode it as 0. */
	uint64_t  dead_extent_root;
	uint64_t  dead_extent_gen;
	/* Sealed volumes only (tessera-encryption.md §5.2); zero otherwise.
	 * key_check = HMAC(K_check, "tessera key check") (§4.2): tells a wrong
	 * key from a corrupt volume before anything is opened. */
	uint8_t   key_check[32];
	/* The AEAD tag of each tree's root block, indexed by tree kind
	 * (TESSERA_BTREE_KIND_INODE .. DEAD_EXT). A root is accepted only if
	 * its own tag matches this one: the top of the Merkle-by-tag chain. */
	uint8_t   root_tags[TESSERA_SB_ROOT_TAGS][16];
	/* Tag of the last journal record this superblock covers: the first
	 * record written after it chains to this tag (§5.3). Zero = start. */
	uint8_t   journal_anchor_tag[16];
	/* Sealed tessera_sb_stats_t (§5.2): the counters and times are zero in
	 * the clear fields above and kept here instead. nonce | ct | tag. */
	uint8_t   sealed_stats[TESSERA_SB_SEALED_STATS_SIZE];
	/* Trailing slack — kept BEFORE crc32/hmac (which sit at the very end)
	 * so any field later carved from it is CRC-covered for free. Sized to
	 * hold the SB at exactly one sector (4096 B); shrink when naming a new
	 * field. 1404 = prior 1692 − 288 B taken by the sealed-volume fields. */
	uint8_t   reserved[1404];
	uint32_t  crc32;                     /* CRC over bytes 0..(crc32 offset) */
	/* Sealed volumes: HMAC-SHA-256(K_meta, superblock with crc32 and hmac
	 * zeroed) (tessera-encryption.md §5.2), checked before any other field
	 * is used. The CRC is still written so tools can spot corruption
	 * without the key. Zero on unsealed volumes. */
	uint8_t   hmac[32];
} tessera_superblock_t;

/* encryption_flags bits (tessera-encryption.md §5.2). */
#define TESSERA_ENC_SEALED      (1u << 0)
#define TESSERA_ENC_KEY_GROUPS  (1u << 1)

/* The superblock's sealed advisory counters (§5.2): 88 bytes of payload,
 * sealed as nonce[24] | ct[88] | tag[16] = 128 bytes in sealed_stats. */
typedef struct TESSERA_PACKED {
	uint64_t  total_blob_count;
	uint64_t  total_pack_count;
	uint64_t  format_time;
	uint64_t  last_mount_time;
	uint8_t   reserved[56];
} tessera_sb_stats_t;

/* Superblock feature flags */
#define TESSERA_FEATURE_ENCRYPTED       (1u << 0)
#define TESSERA_FEATURE_MULTI_LEVEL_MFT (1u << 1)
#define TESSERA_FEATURE_BLOOM_V2        (1u << 2)
/* Every nlink=0 record this volume can hold carries
 * TESSERA_INODE_FLAG_UNLINKED: set by mkfs, or by the kmod once its one-time
 * reachability sweep has freed the unflagged orphans older kmods left
 * (tessera_fs_sweep_legacy_orphans). Compat: an older kmod ignores it. */
#define TESSERA_FEATURE_UNLINKED_FLAG   (1u << 3)
/* A backup disk (backup.md §12): set only at format, sealed with a
 * recovery slot. It holds received versions of adopted groups and is never
 * the source of a backup copy. */
#define TESSERA_FEATURE_BACKUP          (1u << 4)

/* ── Journal header (4096 bytes) ─────────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint8_t   magic[8];                  /* "TJOURNAL" */
	uint32_t  version;
	uint32_t  reserved_a;
	uint64_t  head_seq;
	uint64_t  tail_seq;
	uint64_t  head_block;
	uint64_t  tail_block;
	uint32_t  crc32;                     /* CRC over bytes 0..48 */
	uint8_t   reserved[4044];
} tessera_journal_header_t;

/* ── Journal record header (64 bytes) ──────────────────────────────
 *
 * Bytes 0..28 are the original header content (CRC covers them).
 * Bytes 32..63 are the v3-reserved HMAC slot — v1/v2 zero it; v3
 * fills with HMAC-SHA256(mac_key, header_bytes_with_hmac_zeroed)
 * (covers the same bytes as crc32_header plus the body bytes via
 * crc32_body). reserved_pad keeps the HMAC field 8-byte-aligned and
 * leaves room for a future per-record key-id. */
typedef struct TESSERA_PACKED {
	uint8_t   magic[4];                  /* "TXR\0" */
	uint32_t  record_type;
	uint64_t  sequence;
	uint32_t  body_length;
	uint32_t  block_count;
	uint32_t  crc32_body;
	uint32_t  crc32_header;
	uint8_t   hmac[32];
} tessera_record_header_t;

/* Journal record types (tessera-fs §4.4) */
typedef enum {
	TESSERA_TX_BEGIN          = 1,
	TESSERA_TX_COMMIT         = 2,
	TESSERA_TX_ABORT          = 3,
	TESSERA_INODE_WRITE       = 4,
	TESSERA_INODE_FREE        = 5,
	TESSERA_MANIFEST_REPOINT  = 6,
	TESSERA_DIR_INSERT        = 7,
	TESSERA_DIR_REMOVE        = 8,
	TESSERA_PACK_PUBLISH      = 9,
	TESSERA_PACK_RETIRE       = 10,
	TESSERA_EXTENT_ALLOC      = 11,
	TESSERA_EXTENT_FREE       = 12,
	TESSERA_ROOT_UPDATE       = 13,
	TESSERA_GC_TOMBSTONE      = 14,
	TESSERA_QUOTA_DELTA       = 15,
} tessera_record_type_t;

/* DIR_INSERT / DIR_REMOVE body — variable-length, name bytes follow.
 * Used by the v2.6 dirent log to persist pending dirent ops to the
 * journal between commit_sb flushes. On replay, records re-create
 * the in-memory log so the first post-mount flush re-applies them
 * to the BTREE. */
typedef struct TESSERA_PACKED {
	uint32_t  parent_inode_no;
	uint32_t  inode_no;
	uint16_t  name_len;
	uint8_t   reserved[2];
	/* Generation this record was logged under — see the note on
	 * tessera_jrec_inode_t::generation (#137). Replay drops records at or
	 * below the mounted superblock's generation. */
	uint64_t  generation;
	/* name_len bytes of name follow inline */
} tessera_jrec_dirent_t;

/* INODE_WRITE body — fixed 8-byte header + 144-byte inode_record.
 * Phase B.2 part 2: journals the inode body itself so a crash
 * before commit_sb leaves a complete (dirent + inode) replay set.
 * Without this, replayed dirents would reference inode_nos whose
 * body lives only in dirty_inodes and is lost on power-cut. */
typedef struct TESSERA_PACKED {
	uint32_t  inode_no;
	uint8_t   tombstone;       /* 1 = delete, 0 = put */
	uint8_t   reserved[3];
	/* ★ Generation this record was LOGGED under (#137). Replay must drop
	 * any record whose generation is <= the mounted superblock's: those
	 * describe a state the superblock has already superseded, and applying
	 * one rewrites a live inode with a stale body — manifest_hash and all.
	 * That is how the dev root lost its root directory: a stale INODE_WRITE
	 * for inode 2 restored a manifest_hash whose blob had since been
	 * rewritten, leaving inode 2 dangling and every other inode an orphan.
	 *
	 * ROOT_UPDATE (tessera_jrec_sb_commit) always carried a generation and
	 * was always guarded; these redo records were added later and were not.
	 *
	 * Growing the struct is deliberate: a record written by an older kmod
	 * now fails replay's `body_length <` size check and is DROPPED. Dropping
	 * a stale record is the safe direction — misapplying one is what
	 * destroys a volume. */
	uint64_t  generation;
	/* tessera_inode_record_t body follows (144 bytes). Total = 160. */
} tessera_jrec_inode_t;

/* QUOTA_DELTA body — adjusts a domain's used_bytes, journaled atomically
 * with the data update it corresponds to (tessera-quotas.md §4.4). On
 * replay the delta is applied together with the inode/extent update so
 * on-disk quota accounting stays consistent across a crash. */
typedef struct TESSERA_PACKED {
	uint64_t  domain_id;
	int64_t   delta_bytes;       /* +N grow, -N shrink */
} tessera_jrec_quota_delta_t;

/* ── Pack header (4096 bytes) ────────────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint8_t   magic[8];                  /* "TPACK\0\0\0" */
	uint32_t  version;
	uint32_t  pack_kind;                 /* 0=tiny, 1=small, 2=mixed */
	uint8_t   pack_id[16];               /* UUIDv4 */
	uint64_t  create_time;
	uint64_t  creator_tx_id;
	uint32_t  blob_count;
	uint32_t  index_blocks;
	uint32_t  bloom_bytes;
	uint32_t  bloom_hash_count;
	uint64_t  data_offset;
	uint64_t  data_length;
	uint64_t  total_pack_bytes;
	uint32_t  crc32_header;
	/* Keyed integrity — see SB hmac comment. v3 fills with
	 * HMAC-SHA256(mac_key, pack_header_bytes_with_hmac_zeroed). */
	uint8_t   hmac[32];
	uint8_t   reserved[3972];
} tessera_pack_header_t;

/* ── Pack index entry (48 bytes) ─────────────────────────────────── */

typedef struct TESSERA_PACKED {
	tessera_hash_t  blob_hash;
	uint64_t        data_offset;
	uint32_t        data_size;
	uint32_t        flags;               /* see below */
} tessera_pack_index_entry_t;

#define TESSERA_BLOB_FLAG_MANIFEST  (1u << 0)
#define TESSERA_BLOB_FLAG_CHUNK     (1u << 1)
#define TESSERA_BLOB_FLAG_INLINE    (1u << 2)

/* ── Blob descriptor (16 bytes; precedes blob bytes in pack data) ── */

typedef struct TESSERA_PACKED {
	uint8_t   magic[4];                  /* "TBLB" */
	uint32_t  uncompressed_size;
	uint32_t  compressed_size;           /* 0 = not compressed */
	uint32_t  reserved;
} tessera_blob_descriptor_t;

/* ── Pack footer (4096 bytes) ────────────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint8_t   magic[8];                  /* "TPACKEND" */
	uint32_t  blob_count_check;
	uint32_t  crc32_pack;
	uint8_t   reserved[4080];
} tessera_pack_footer_t;

/* ── Manifest header (32 bytes) ──────────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint8_t   magic[4];                  /* "TMFT" */
	uint16_t  version;
	uint8_t   manifest_kind;
	uint8_t   level;
	uint64_t  logical_size;
	uint64_t  chunk_size_avg;
	uint32_t  entry_count;
	uint32_t  reserved;
} tessera_manifest_header_t;

typedef enum {
	TESSERA_MFT_INLINE        = 1,
	TESSERA_MFT_CHUNK_LIST    = 2,
	TESSERA_MFT_CHUNK_TREE    = 3,
	TESSERA_MFT_DIRECTORY     = 4,
	TESSERA_MFT_SYMLINK       = 5,
	TESSERA_MFT_XATTR_STORE   = 6,
	TESSERA_MFT_GC_ROOT_LIST  = 7,
	/* v2 (added 2026-04-30): two-level DIRECTORY for huge dirs.
	 * Body holds tessera_dir_bucket_record_t entries pointing at
	 * inner DIRECTORY manifests, each holding a hash-range slice of
	 * the entries. Promoted from flat DIRECTORY when body crosses
	 * a threshold (~4 KiB). Lookup: hash(name) → binary-search
	 * outer for largest first_hash ≤ hash → descend into bucket. */
	TESSERA_MFT_DIRECTORY_2L  = 8,
	/* v2.5 (added 2026-05-02): content-addressed B+tree directory.
	 * Each node is its own manifest blob. Inner nodes hold sorted
	 * (max_name_hash, child_node_hash) records; leaf nodes hold
	 * sorted (name_hash, name, inode_no) records. The dir's
	 * manifest_hash points at the root node. Mutation = COW path
	 * of O(log_F N) nodes; lookup = O(log_F N) descent. F = fanout
	 * (~32 leaf entries / ~64 inner entries per node).
	 *
	 * Replaces DIRECTORY_2L for new mutations. The 2L code paths
	 * stay for read compatibility with older volumes; the first
	 * mutation on a 2L parent walks all entries and rebuilds as
	 * BTREE. */
	TESSERA_MFT_DIRECTORY_BTREE = 9,
} tessera_manifest_kind_t;

/* DIRECTORY_BTREE node header — first 8 bytes after the manifest's
 * 32-byte common header. Body is `count` records following the
 * header. Records are 40 B each for inner, variable for leaf:
 *
 *   inner record (40 B): u64 max_name_hash, tessera_hash_t child_hash
 *   leaf  record (var):  u64 name_hash, u16 name_len, name bytes,
 *                        u64 inode_no
 */
typedef struct TESSERA_PACKED {
	uint8_t   leaf_flag;     /* 0 = inner, 1 = leaf */
	uint8_t   reserved[3];
	uint32_t  count;
} tessera_dir_btree_node_header_t;

#define TESSERA_DIR_BTREE_FANOUT_LEAF   32u   /* split when leaf > this */
#define TESSERA_DIR_BTREE_FANOUT_INNER  64u   /* split when inner > this */

/* ── Directory bucket record (40 bytes/entry, kind=DIRECTORY_2L) ── */

typedef struct TESSERA_PACKED {
	uint64_t        first_name_hash;     /* smallest dir_name_hash in bucket */
	tessera_hash_t  bucket_manifest_hash;/* inner flat DIRECTORY manifest */
} tessera_dir_bucket_record_t;

/* ── Chunk record (kind = CHUNK_LIST, 48 bytes/entry) ───────────── */

typedef struct TESSERA_PACKED {
	tessera_hash_t  chunk_hash;
	uint64_t        logical_offset;
	uint32_t        uncompressed_size;
	uint32_t        flags;               /* bit 2 = ZERO_HOLE */
} tessera_chunk_record_t;

#define TESSERA_CHUNK_FLAG_ZERO_HOLE  (1u << 2)

/* ── Tree record (kind = CHUNK_TREE, 40 bytes/entry) ────────────── */

typedef struct TESSERA_PACKED {
	tessera_hash_t  child_manifest_hash;
	uint64_t        logical_offset;
} tessera_tree_record_t;

/* ── Inode record (144 bytes) ────────────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint32_t  inode_no;                  /* denormalized; same as table key */
	uint32_t  gen;                       /* increments per write */
	uint32_t  mode;                      /* POSIX mode incl. S_IFMT */
	/* For a directory: the inode number of its parent directory, set at
	 * mkdir and re-pointed on a cross-directory rename. Enables an
	 * arbitrary-depth ancestor walk (the rename "move into own subtree"
	 * loop check) and an accurate ".." d_fileno without an in-memory
	 * descent chain. 0 = unknown (legacy inode / non-directory); the root
	 * dir is its own parent by convention (TESSERA_INODE_ROOT_DIR).
	 * Carved from the former reserved_a — old volumes read it as 0. */
	uint32_t  parent_dir_inode;
	uint32_t  uid;
	uint32_t  gid;
	uint64_t  atime_ns;
	uint64_t  mtime_ns;
	uint64_t  ctime_ns;
	uint64_t  btime_ns;
	uint64_t  size;
	uint32_t  nlink;
	uint32_t  flags;                     /* see below */
	tessera_hash_t  manifest_hash;
	tessera_hash_t  xattr_hash;
	/* Quota domain this inode belongs to (tessera-quotas.md §4.1).
	 * 0 = not in any domain (global/legacy); else a tessera_quota_domain
	 * record id. Set once at create (inherited from parent); changed only
	 * by a cross-domain rename. Carved from the former reserved_b[8]. */
	uint64_t  quota_domain;
} tessera_inode_record_t;

/* ── Quota domain record (128 bytes, tessera-quotas.md §4.2) ────────
 *
 * One per-directory-tree quota domain. Stored in the btree keyed by
 * domain_id (under a 'Q' key prefix). Small (~128 B), so even 10K
 * active domains is ~1 MiB of metadata. `dedup_policy` + `domain_salt`
 * are immutable after creation (changing them would orphan every
 * already-stored chunk hash in the domain).
 */
typedef struct TESSERA_PACKED {
	uint64_t  domain_id;          /* primary key; monotonic from the SB */
	uint64_t  root_inode_no;      /* the directory marked as quota root */
	uint64_t  limit_bytes;        /* hard limit; logical bytes */
	uint64_t  used_bytes;         /* current usage; logical bytes */
	uint64_t  limit_inodes;       /* V1: 0 (V2 inode quotas) */
	uint64_t  used_inodes;        /* V1: 0 */
	uint64_t  snapshot_reserve_bytes; /* V1: 0 (V2 snapshot accounting) */
	uint8_t   dedup_policy;       /* 0=global, 1=deferred, 2=salted (§20.2) */
	uint8_t   flags;              /* TESSERA_QD_* (0 on every older record) */
	uint8_t   pad[6];
	uint8_t   domain_salt[32];    /* set iff salted; else zero */
	/* tessera-encryption.md §5.4: the key group the domain's contents are
	 * encrypted under (0 = none), and a MAC under the group's K_gmeta over
	 * domain_id, root_inode_no, dedup_policy, domain_salt and key_group,
	 * so nobody without the key can move the domain out of its group or
	 * change its salt. Both zero on a domain in no group. */
	uint64_t  key_group;
	uint8_t   group_mac[16];
	uint8_t   reserved[8];        /* future: nested-domain ptr */
} tessera_quota_domain_t;

/* A domain root made empty for a restore from a backup disk (backup.md
 * §15.10): BK_RESTORE may restore into this root once, and clears it. Set
 * only by TESSERA_IOC_QUOTA_GROUP_RESTORE on a domain of a group adopted
 * from another volume; covered by group_mac when set. */
#define TESSERA_QD_RESTORE_ROOT  0x01u
#define TESSERA_QD_FLAGS_KNOWN   TESSERA_QD_RESTORE_ROOT

/* ── Key-group record (128 bytes, tessera-encryption.md §5.4) ───────
 *
 * Lives in the quota tree beside the domain records, under keys whose
 * first byte is TESSERA_QUOTA_GROUP_PREFIX (domain ids never reach it).
 * A volume with any of these sets TESSERA_INCOMPAT_KEY_GROUPS, so an older
 * kernel neither misreads them as domains nor writes plain blobs into an
 * encrypted domain. `mac` is under the group's K_gmeta over every field
 * before it, so the generation (§8) can't be rolled back without the key.
 */
typedef struct TESSERA_PACKED {
	uint64_t  group_id;           /* 1..2^56-1 */
	uint8_t   key_id[16];         /* the GK's Arca id */
	uint8_t   check[32];          /* tessera_key_check(GK, uuid, group_id) */
	uint32_t  suite;              /* TESSERA_SUITE_* */
	uint32_t  pad;
	uint64_t  generation;         /* the group's generation (§8) */
	uint8_t   mac[16];
	/* The uuid the group's keys are derived with and its units' AAD
	 * names (tessera-encryption.md §6.3, backup.md §11): zero = the
	 * volume's own. A group received from another volume (a backup, a
	 * restore) keeps its origin's, so its ciphertext opens unchanged.
	 * Set once; under the MAC when non-zero. */
	uint8_t   key_uuid[16];
	uint8_t   reserved[24];
} tessera_key_group_t;

#define TESSERA_QUOTA_GROUP_PREFIX  0xFFu
#define TESSERA_KEY_GROUP_ID_MAX    ((1ull << 56) - 1)

/* dedup_policy values (tessera-fs.md §20.2). */
#define TESSERA_DEDUP_GLOBAL    0u
#define TESSERA_DEDUP_DEFERRED  1u
#define TESSERA_DEDUP_SALTED    2u

/* quota_features bits (SB.quota_features). */
#define TESSERA_QUOTA_FEATURE_LOGICAL_BYTES  (1ull << 0)  /* V1 */

/* B+tree `tree_kind` values (tessera_btree_node_header.tree_kind). 3 is the
 * snapshots tree (kmod), so quota takes 4. */
#define TESSERA_BTREE_KIND_INODE     0u
#define TESSERA_BTREE_KIND_PACK_REG  1u
#define TESSERA_BTREE_KIND_FREE_EXT  2u
#define TESSERA_BTREE_KIND_SNAPSHOT  3u
#define TESSERA_BTREE_KIND_QUOTA     4u
/* Blob→pack acceleration index: key = 32-byte blob hash, value = 16-byte
 * pack_id. Resolves a content-hash to a pack in O(log n) so cold reads don't
 * scan the whole pack registry. Best-effort (a reader verifies the blob is
 * actually in the named pack and falls back to a scan on a stale entry), so it
 * needs no strict transactional upkeep across repack/GC. sb.blob_index_root==0
 * means "no index" — every consumer falls back to the scan. */
#define TESSERA_BTREE_KIND_BLOB_INDEX 5u
#define TESSERA_BLOB_INDEX_KEY_SIZE   32u
#define TESSERA_BLOB_INDEX_VAL_SIZE   16u

/* Dead-extent log (sb.dead_extent_root): extents that are allocated and
 * durably written but intentionally absent from the pack registry — the
 * losing copy of a `deferred` duplicate append (§20.2). Unlike the blob
 * index this is NOT best-effort: an entry lost here leaks its extent
 * permanently, because GC pass 2 enumerates from the pack registry and
 * therefore cannot see an unregistered extent at all.
 *
 * Key = start_sector as u64 BIG-ENDIAN so the tree orders by disk position
 * and a drain walks the volume forwards. Value = tessera_dead_extent_t. */
#define TESSERA_BTREE_KIND_DEAD_EXT   6u
#define TESSERA_DEAD_EXT_KEY_SIZE     8u
#define TESSERA_DEAD_EXT_VAL_SIZE     24u

typedef struct TESSERA_PACKED {
	uint64_t  length_sectors;   /* total sectors to return to the allocator */
	uint32_t  flags;            /* registry-entry flags; MULTI_EXTENT drives
	                             * the free path exactly as in GC apply */
	uint32_t  reserved0;
	uint64_t  pel_sector;       /* MULTI_EXTENT only: the PEL chain head,
	                             * 0 otherwise. Resolved at record time so
	                             * the drain never reads the content zone. */
} tessera_dead_extent_t;

/* Inode flags (tessera-fs §7.2) */
#define TESSERA_INODE_FLAG_IMMUTABLE   (1u << 0)
#define TESSERA_INODE_FLAG_APPEND_ONLY (1u << 1)
#define TESSERA_INODE_FLAG_NODUMP      (1u << 2)
#define TESSERA_INODE_FLAG_OPAQUE      (1u << 3)
#define TESSERA_INODE_FLAG_SUBVOL_ROOT (1u << 4)
/* manifest_hash names a LEAF manifest — one with no child hashes (INLINE,
 * SYMLINK). The GC liveness walk can push the hash as live WITHOUT fetching
 * it: an INLINE manifest carries the file body, and fetching 162k of them
 * cost 2.5 GiB of the 3 GiB a pass read on the dev root (2026-09-06), all
 * discarded. A STALE flag (set, but manifest_hash since repointed at a
 * CHUNK_LIST) would make the walk skip that file's chunk hashes and could
 * free a dedup'd chunk in another pack — so every writer of manifest_hash
 * goes through tessera_fs_ino_set_mft(), fsck checks flag against kind, and
 * the walk's verify mode fetches anyway and counts lies. Absent = unknown =
 * fetch (every pre-existing record). */
#define TESSERA_INODE_FLAG_MFT_LEAF    (1u << 5)
/* The record's last name was removed (nlink went to 0 through unlink, rmdir
 * or rename-over) and it survives only until its last reference closes.
 * Persisted so a crash in that window leaves an orphan recovery can tell
 * apart from a record whose nlink is merely unset: a writable mount deletes
 * nlink==0 records carrying this flag (tessera_fs_reap_unlinked). */
#define TESSERA_INODE_FLAG_UNLINKED    (1u << 6)

/* ── B+tree node header (64 bytes) ─────────────────────────────────
 *
 * Bytes 0..24 are the original CRC-covered header. Bytes 32..63
 * are the v3-reserved HMAC slot (zeroed by v1/v2). Adding the slot
 * inline keeps the auth tag co-located with the bytes it
 * authenticates and avoids a sidecar tree on the metadata hot path.
 * Cost is negligible: only the free-extent tree loses 2 entries
 * per 4 KiB block (254→252); inode and pack-registry trees keep
 * the same fanout. */
typedef struct TESSERA_PACKED {
	uint8_t   magic[4];                  /* "TBTR" */
	uint16_t  version;
	uint8_t   node_kind;                 /* 0 = leaf, 1 = internal */
	uint8_t   tree_kind;                 /* 0 = inode, 1 = pack-reg, 2 = free-ext */
	uint32_t  entry_count;
	uint32_t  key_size;
	uint32_t  value_size;
	uint32_t  reserved_a;
	uint32_t  crc32;
	uint32_t  reserved_b;
	uint8_t   hmac[32];
} tessera_btree_node_header_t;

/* ── Pack registry entry (64 bytes) ──────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint8_t   pack_id[16];
	uint64_t  start_sector;
	uint64_t  length_sectors;
	uint32_t  blob_count;
	uint32_t  pack_kind;
	uint64_t  total_bytes;
	uint64_t  create_time;
	uint32_t  reachable_blobs;           /* 0 = never scanned */
	uint32_t  flags;                     /* SEALED, RETIRING */
} tessera_registry_entry_t;

#define TESSERA_REGISTRY_FLAG_SEALED        (1u << 0)
#define TESSERA_REGISTRY_FLAG_RETIRING      (1u << 1)
/* MULTI_EXTENT — pack body spans multiple non-contiguous data-zone
 * extents (ZFS-style "gang" fallback when the data zone is too
 * fragmented to allocate the pack contiguously).
 *
 *   set:    start_sector points at a 1-sector "pack extent list"
 *           (PEL, see tessera_pack_extent_list_t below) that holds
 *           the actual extent vector. length_sectors is the sum of
 *           the extents' lengths (= the logical pack body length).
 *   clear:  (start_sector, length_sectors) describe one contiguous
 *           extent containing the whole pack — fast path, identical
 *           to the v1/v2 layout. */
#define TESSERA_REGISTRY_FLAG_MULTI_EXTENT  (1u << 2)
/* KEY_GROUP: the pack belongs to a key group (tessera-encryption §5.5): its
 * front is sealed under the group's K_gmeta and every blob under K_gblob,
 * whatever the volume. Readers open it with the group named in its prelude;
 * GC and repack leave it alone until they can handle groups (E4.5). */
#define TESSERA_REGISTRY_FLAG_KEY_GROUP     (1u << 3)

/* Pack extent list (PEL) — one sector. Lives in the data zone,
 * allocated whenever a pack publish falls back to multi-extent.
 * Reader path reads this sector first to discover the extent vector,
 * then issues bread per extent.
 *
 * Layout: 4096 bytes. 32-byte header + extents[N] + crc32 at the
 * end. With 16-byte extent records, N_MAX = (4096 - 32 - 4) / 16
 *                                         = 254 extents.
 *
 * Per pack overhead: one extra sector (4 KiB) when multi-extent is
 * triggered. Fast path (single contiguous extent) pays nothing —
 * the flag bit drives the lookup and PEL is never allocated. */
typedef struct TESSERA_PACKED {
	uint64_t  start_sector;
	uint64_t  length_sectors;
} tessera_pack_extent_t;

#define TESSERA_PEL_MAGIC                   ((uint64_t)0x315056454C455054ULL) /* "TPELEV01" */
#define TESSERA_PEL_MAX_EXTENTS             253u

typedef struct TESSERA_PACKED {
	uint64_t              magic;        /* TESSERA_PEL_MAGIC */
	uint32_t              version;      /* 1 */
	uint32_t              extent_count; /* extents in THIS PEL only */
	uint64_t              total_length; /* sum across the entire CHAIN
	                                     * (only meaningful in the head
	                                     * PEL — continuation PELs may
	                                     * leave it 0). */
	/* PEL chaining: when one PEL can't hold all the extents for a
	 * pack (severe data-zone fragmentation; the cap is 253 extents
	 * per sector), the writer allocates a continuation PEL and links
	 * it here. Reader walks the chain until next_pel_sector == 0.
	 *
	 * Format-compat: pre-chaining writers always wrote 0 here (the
	 * field was named `reserved`); pre-chaining readers always
	 * ignored it. So old volumes mounted by new readers see 0 and
	 * stop after one PEL — same behaviour as before. New volumes
	 * mounted by old readers would be silently truncated, which is
	 * why we never wrote a non-zero value historically. */
	uint64_t              next_pel_sector;
	tessera_pack_extent_t extents[TESSERA_PEL_MAX_EXTENTS];
	uint8_t               pad[12];
	uint32_t              crc32;        /* CRC over bytes 0..(crc32 offset) */
} tessera_pack_extent_list_t;

/* ── Snapshot record (64 bytes) ─────────────────────────────────────
 *
 * One per commit_sb when the snapshots feature is active (v2). The
 * b+tree key is the 8-byte big-endian generation; the value is this
 * record. Every commit appends one. Retention pruning (log-decay,
 * pressure-based) runs from a separate v2 helper. Held-snapshots
 * provide GC anchoring (their roots' manifest hashes union into the
 * live set) so older history isn't reclaimed.
 *
 * `reason_tag` is human-readable: "auto", "user", "rollback", etc.
 */
typedef struct TESSERA_PACKED {
	uint64_t  generation;
	uint64_t  timestamp_ns;
	uint64_t  inode_root;
	uint64_t  pack_registry_root;
	uint64_t  free_extent_root;
	uint8_t   reason_tag[16];
	uint8_t   reserved[8];
} tessera_snapshot_record_t;

#define TESSERA_SNAPSHOT_RECORD_SIZE  64u

/* ── Free-extent record (16 bytes) ───────────────────────────────── */

typedef struct TESSERA_PACKED {
	uint64_t  start_sector;
	uint64_t  length_sectors;
} tessera_free_extent_t;

/* ── Static size assertions ──────────────────────────────────────── */

#define TESSERA_STATIC_ASSERT(expr, name) \
	typedef char tessera_static_assert_##name[(expr) ? 1 : -1]

TESSERA_STATIC_ASSERT(sizeof(tessera_key_slot_t)          == 256,  key_slot_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_superblock_t)        == 4096, superblock_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_journal_header_t)    == 4096, journal_header_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_record_header_t)     == TESSERA_RECORD_HEADER_SIZE,     record_header_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_pack_header_t)       == 4096, pack_header_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_pack_index_entry_t)  == 48,   pack_index_entry_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_blob_descriptor_t)   == TESSERA_BLOB_DESCRIPTOR_SIZE,   blob_descriptor_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_pack_footer_t)       == 4096, pack_footer_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_manifest_header_t)   == TESSERA_MANIFEST_HEADER_SIZE,   manifest_header_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_chunk_record_t)      == 48,   chunk_record_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_tree_record_t)       == 40,   tree_record_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_inode_record_t)      == 144,  inode_record_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_quota_domain_t)      == 128,  quota_domain_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_key_group_t)         == 128,  key_group_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_btree_node_header_t) == TESSERA_BTREE_NODE_HEADER_SIZE, btree_node_header_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_registry_entry_t)    == 64,   registry_entry_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_free_extent_t)       == 16,   free_extent_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_snapshot_record_t)   == 64,   snapshot_record_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_dir_bucket_record_t) == 40,   dir_bucket_record_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_pack_extent_t)       == 16,   pack_extent_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_pack_extent_list_t)  == 4096, pack_extent_list_size);

#ifdef __cplusplus
}
#endif

#endif /* TESSERA_FORMAT_H_ */
