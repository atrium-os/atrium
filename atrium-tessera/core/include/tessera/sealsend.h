/*
 * sealsend.h — the sealed send stream and inode sets
 * (docs/spec/backup.md §11, tessera-fs.md §16, tessera-encryption.md §6.3).
 *
 * A sealed stream copies one key group's ciphertext as stored, so a backup
 * disk never holds a person's plaintext. A version is an *inode set*: the
 * domain's inode records at a snapshot, in chunks by inode range, each a
 * sealed group blob, listed by a set blob whose keyed id names the version.
 *
 * Writing needs nothing but the group's K_gmeta (the stream's MACs); the
 * blobs are passed in sealed. Receiving needs the group's keys: every blob is
 * opened (its AEAD tag), its keyed id recomputed over the plaintext and
 * compared, and the plaintext wiped before the *sealed* bytes go to the
 * caller's store. Every length is bounded before anything is buffered.
 */
#ifndef TESSERA_SEALSEND_H_
#define TESSERA_SEALSEND_H_

#include "tessera/format.h"
#include "tessera/seal.h"
#include "tessera/manifest.h"

#ifdef __cplusplus
extern "C" {
#endif

#define TESSERA_SS_VERSION        2u
#define TESSERA_SS_FLAG_SEALED    (1u << 2)
/* The largest plaintext blob a stream carries. */
#define TESSERA_SS_MAX_PLAIN      (16u << 20)
#define TESSERA_SS_HEADER_SIZE    384u
#define TESSERA_SS_RECORD_HEADER  16u
#define TESSERA_SS_FOOTER_SIZE    32u

/* Record kinds (tessera-fs.md §16.4). */
#define TESSERA_SS_HAS            1u
#define TESSERA_SS_BLOB           2u
#define TESSERA_SS_END_TARGET     4u

typedef struct {
	tessera_hash_t        target;       /* the inode set's keyed id */
	tessera_hash_t        source;       /* the version it builds on; zero = full */
	uint8_t               origin_uuid[16]; /* the group's key uuid */
	uint64_t              generation;   /* the snapshot's generation */
	uint32_t              hash_alg;     /* TESSERA_HASH_ALG_* of the keyed ids */
	tessera_key_group_t   group;        /* MAC'd under K_gmeta */
	tessera_quota_domain_t domain;      /* MAC'd under K_gmeta (salt for ids) */
} tessera_ss_header_t;

/* Where a writer puts bytes and a reader gets them: all `len` bytes, or an
 * error (TESSERA_EIO for a stream that ends early). */
typedef int (*tessera_ss_out_fn)(void *ctx, const uint8_t *buf, size_t len);
typedef int (*tessera_ss_in_fn)(void *ctx, uint8_t *buf, size_t len);

typedef struct {
	const tessera_group_keys_t *g;
	tessera_ss_out_fn out;
	void          *ctx;
	uint8_t        head_mac[16];
	tessera_hash_t chain;     /* over every record header and id, in order */
	uint32_t       count;
	uint32_t       crc;
	int            ended;
} tessera_ss_writer_t;

/* Begin a stream: the header, with its MAC. TESSERA_EINVAL when the group
 * record is another group's or the origin isn't the keys' uuid. */
int tessera_ss_write_begin(tessera_ss_writer_t *w, const tessera_group_keys_t *g,
        const tessera_ss_header_t *h, tessera_ss_out_fn out, void *ctx);
/* A blob as stored: nonce | ciphertext | tag. */
int tessera_ss_write_blob(tessera_ss_writer_t *w, const tessera_hash_t id,
        const uint8_t *sealed, size_t sealed_len);
/* A blob the receiver said it holds (HAVE). */
int tessera_ss_write_has(tessera_ss_writer_t *w, const tessera_hash_t id);
/* END_TARGET and the footer. */
int tessera_ss_write_end(tessera_ss_writer_t *w, const tessera_hash_t target);

/* The receiver's side. `have` answers 1 when the receiver holds an id,
 * pending ones included, in O(1) (its index or bloom): a HAS naming one it
 * lacks is refused, and so is a BLOB it already holds (a replayed or
 * repeated record). `store` takes a checked blob, still sealed, as
 * *pending*: the stream is proven whole only by the footer, after the last
 * store. On any failure `discard` is called once and must drop every
 * pending blob of this receive. TESSERA_OK still makes no version: the
 * caller first walks the closure from the header's target (step 3). */
typedef int (*tessera_ss_have_fn)(void *ctx, const tessera_hash_t id);
typedef int (*tessera_ss_store_fn)(void *ctx, const tessera_hash_t id,
        const uint8_t *sealed, size_t len);
typedef void (*tessera_ss_discard_fn)(void *ctx);

typedef struct {
	const tessera_group_keys_t *g;   /* the group's keys, loaded */
	uint32_t       hash_alg;         /* the ids' algorithm the receiver uses */
	uint64_t       after_generation; /* refuse a snapshot not newer than this */
	const uint8_t *source;           /* the version this must build on, or
	                                  * NULL for a full stream */
	tessera_ss_have_fn  have;
	tessera_ss_store_fn store;
	tessera_ss_discard_fn discard;
	void          *ctx;
	uint32_t       max_records;      /* refuse a stream with more; 0 is refused */
	uint64_t       max_bytes;        /* or more sealed bytes; 0 is refused */
} tessera_ss_recv_opts_t;

/* Read and check a whole stream. TESSERA_EAUTH for anything that doesn't
 * hold (a MAC, a tag, an id, a count, the chain), TESSERA_EINVAL for a
 * malformed or out-of-bounds field, TESSERA_ENOKEY for another group's
 * stream, TESSERA_EIO for a cut one. `hdr_out` (may be NULL) is filled once
 * the header checked. */
int tessera_ss_receive(tessera_ss_in_fn in, void *in_ctx,
        const tessera_ss_recv_opts_t *o, tessera_ss_header_t *hdr_out);

/* ── blobs of a group ─────────────────────────────────────────────── */

/* Seal `pt` as a blob of the group in domain `d`: out = len + 40 bytes,
 * id = its keyed id under K_gid[d]. */
int tessera_ss_seal_blob(const tessera_group_keys_t *g,
        const tessera_quota_domain_t *d, uint32_t hash_alg,
        const uint8_t *pt, size_t len, uint8_t *out, tessera_hash_t id);
/* Open a sealed blob and check its keyed id: pt gets len - 40 bytes,
 * zeroed on any failure (TESSERA_EAUTH). */
int tessera_ss_open_blob(const tessera_group_keys_t *g,
        const tessera_quota_domain_t *d, uint32_t hash_alg,
        const tessera_hash_t id, const uint8_t *in, size_t len, uint8_t *pt);

/* ── inode sets ───────────────────────────────────────────────────── */

/* A chunk holds the inodes whose number >> SHIFT is its range, so making
 * or deleting a file changes one chunk. */
#define TESSERA_INODE_CHUNK_SHIFT   8u
#define TESSERA_INODE_CHUNK_MAX     (1u << TESSERA_INODE_CHUNK_SHIFT)
#define TESSERA_INODE_CHUNK_HDR     32u
#define TESSERA_INODE_CHUNK_BYTES(n) \
	(TESSERA_INODE_CHUNK_HDR + (size_t)(n) * sizeof(tessera_inode_record_t))
#define TESSERA_INODE_SET_HDR       40u
#define TESSERA_INODE_SET_ENTRY     40u
#define TESSERA_INODE_SET_MAX \
	((TESSERA_SS_MAX_PLAIN - TESSERA_INODE_SET_HDR) / TESSERA_INODE_SET_ENTRY)
/* A set's boundaries (backup.md §13.10): the roots of the group's other
 * domains. A domain's root may be moved into another domain of its group,
 * so a version's directory can name one; it is that folder's own version,
 * so the entry is left out of this one, and of its restore. At most one
 * per quota domain of a volume. */
#define TESSERA_INODE_SET_MAX_BOUNDS 256u

typedef struct {
	uint64_t       range;     /* inode_no >> TESSERA_INODE_CHUNK_SHIFT */
	tessera_hash_t chunk;     /* the chunk blob's keyed id */
} tessera_inode_set_entry_t;

/* Encode a chunk: `recs` ascending by inode_no, every one in `range`,
 * 1..TESSERA_INODE_CHUNK_MAX of them; out holds
 * TESSERA_INODE_CHUNK_BYTES(n). */
int tessera_inode_chunk_encode(uint64_t range,
        const tessera_inode_record_t *recs, uint32_t n, uint8_t *out,
        size_t cap, size_t *len);
/* Decode one, checking it is the chunk of `range` the set named: order,
 * range, count and size. */
int tessera_inode_chunk_decode(const uint8_t *in, size_t len, uint64_t range,
        tessera_inode_record_t *out, uint32_t cap, uint32_t *n);

/* Encode a set: entries ascending by range, at most TESSERA_INODE_SET_MAX,
 * then the boundaries: ascending, nonzero, never the root, at most
 * TESSERA_INODE_SET_MAX_BOUNDS. The header's word at 28 counts them; the
 * set's size is TESSERA_INODE_SET_BYTES(n, nb). */
#define TESSERA_INODE_SET_BYTES(n, nb) (TESSERA_INODE_SET_HDR + \
	(size_t)(n) * TESSERA_INODE_SET_ENTRY + (size_t)(nb) * 8u)
int tessera_inode_set_encode(uint64_t generation, uint64_t root_inode,
        const tessera_inode_set_entry_t *e, uint32_t n,
        const uint64_t *bounds, uint32_t nb, uint8_t *out,
        size_t cap, size_t *len);
/* `bounds` may be NULL (they are checked, not copied); else it holds
 * TESSERA_INODE_SET_MAX_BOUNDS. `nb` may be NULL. */
int tessera_inode_set_decode(const uint8_t *in, size_t len,
        uint64_t *generation, uint64_t *root_inode,
        tessera_inode_set_entry_t *out, uint32_t cap, uint32_t *n,
        uint64_t *bounds, uint32_t *nb);

/* The chunk of a version's inode set that holds `ino`: a version is read
 * with its own inode set as a private inode table (backup.md §11,
 * B0-M1), never the volume's, since its numbers are its origin's. -1 when
 * no chunk covers it. */
int tessera_inode_set_find(const tessera_inode_set_entry_t *e, uint32_t n,
        uint64_t ino);

/* ── the closure of a version ─────────────────────────────────────── */

/* `fetch` gives a blob's sealed bytes (valid until the next call), or
 * TESSERA_ENOENT. `visit` sees every id of the closure: 0 = first time
 * (the walk goes on into it), 1 = seen already, < 0 stops the walk with
 * that error (a receiver checking its closure answers TESSERA_ENOENT for
 * an id it lacks). `inode` (may be NULL) sees each inode record of the
 * set, in order. Data chunks are visited, never fetched or opened. */
typedef int (*tessera_ss_fetch_fn)(void *ctx, const tessera_hash_t id,
        const uint8_t **sealed, size_t *len);
typedef int (*tessera_ss_visit_fn)(void *ctx, const tessera_hash_t id);
typedef int (*tessera_ss_inode_fn)(void *ctx,
        const tessera_inode_record_t *rec);

/* Where a walk stopped, for the caller's log: the step, the blob or
 * record it was on, and for a manifest its kind and the kinds the
 * reference to it may name. */
typedef struct {
	const char     *step;
	tessera_hash_t  id;
	uint32_t        ino;
	uint32_t        mode;
	int             kind;       /* -1 when not a manifest */
	uint32_t        may;
} tessera_ss_walk_note_t;

typedef struct {
	const tessera_group_keys_t   *g;
	const tessera_quota_domain_t *d;
	uint32_t             hash_alg;
	tessera_ss_fetch_fn  fetch;
	tessera_ss_visit_fn  visit;
	tessera_ss_inode_fn  inode;
	void                *ctx;
	uint32_t             max_nodes;   /* refuse a closure with more ids; 0 is refused */
	tessera_ss_walk_note_t *note;     /* may be NULL; where it stopped */
} tessera_ss_walk_t;

/* Walk the closure of the version whose inode set is `target`: the set,
 * its chunks, every inode's content and xattr manifests and what they
 * name (chunk lists' data, trees, directory buckets and B-tree nodes).
 * Every blob it opens is checked (tag and keyed id) and wiped after; a
 * chunk must be the one of the range the set names. `generation` (may be
 * NULL) gets the set's. Iterative, so a deep tree uses heap, not stack. */
int tessera_ss_walk(const tessera_ss_walk_t *w, const tessera_hash_t target,
        uint64_t *generation);

/* ── a version's tree, checked (backup.md §11, W-L1, W-L2) ─────────── */

/* Every inode of a version with what its directories say about it: read
 * through the version's own set, never the volume's table. */
typedef struct {
	tessera_inode_record_t *recs;     /* ascending inode_no */
	uint32_t               *nlink;    /* recounted from the entries */
	uint32_t               *parent;   /* a directory's parent's index */
	uint32_t               *rank;     /* order among restored inodes */
	uint32_t                n;
	uint32_t                root;     /* index of the root directory */
	uint32_t                unreached; /* inodes no entry names (dropped) */
	uint32_t                skipped;  /* devices, fifos, sockets (dropped) */
	uint64_t               *bounds;   /* the set's boundaries, ascending */
	uint32_t                nbounds;
	uint32_t                bounded;  /* entries left out as boundaries */
} tessera_version_t;

/* Walk the version (as tessera_ss_walk, same bounds) and check its tree:
 * the set's root is in it and a directory; every entry of every directory
 * (flat, 2L buckets, B-tree leaves) names an inode of the set or one of
 * its boundaries, which is left out (ENOENT for a dangling one; EINVAL
 * for a boundary that is also in the set); a directory has one parent, the root none, and every
 * directory reaches the root (ELOOP for a cycle, EINVAL for two parents).
 * nlink is recounted: a file's from its entries, a directory's as 2 plus
 * its subdirectories. Free with tessera_version_free. */
int  tessera_version_load(const tessera_ss_walk_t *w,
         const tessera_hash_t target, tessera_version_t *v);
void tessera_version_free(tessera_version_t *v);
/* Index of `ino` in v, or -1. */
int  tessera_version_find(const tessera_version_t *v, uint64_t ino);
/* The number a restored inode gets: the root goes to `root_to` (the
 * restore's directory), every other reached inode to first_free + its
 * rank among reached non-root inodes. 0 for an unreached or unknown one. */
uint64_t tessera_version_renumber(const tessera_version_t *v, uint64_t ino,
         uint64_t root_to, uint64_t first_free);

/* How many numbers a restore takes besides the root's: reserve
 * [first_free, first_free + count) in one step before writing anything. */
uint32_t tessera_version_count(const tessera_version_t *v);

/* v1 xattrs are inline in XATTR_STORE manifests and there are no ACLs, so
 * the walk follows everything a version holds. Once blob-valued xattrs or
 * ACLs exist the walk must follow them, and restore must drop ACL entries
 * (their uids are the old machine's) and every xattr outside `user.`. */

/* Restoring a record that came from another machine (backup.md §11,
 * B0-M2): the owner is the policy's, never the record's; setuid, setgid
 * and sticky go; only regular files, directories and symlinks pass; a
 * symlink's target is at most TESSERA_RESTORE_SYMLINK_MAX bytes.
 * TESSERA_EINVAL refuses the record. */
#define TESSERA_RESTORE_SYMLINK_MAX 1024u
typedef struct {
	uint32_t uid;
	uint32_t gid;
} tessera_restore_policy_t;
int tessera_inode_restore_clean(tessera_inode_record_t *r,
        const tessera_restore_policy_t *p);
/* A restored symlink's target, from its manifest: as long as the record
 * says, 1..TESSERA_RESTORE_SYMLINK_MAX bytes, no NUL. 1 when it passes. */
int tessera_restore_symlink_ok(const uint8_t *target, size_t len,
        const tessera_inode_record_t *r);

/* ── versions on a backup disk (backup.md §12.4) ───────────────────── */

/* A version is a GC root (TESSERA_GC_ROOT_VERSION) named
 * "backup/<group>/<domain>/<generation>", each 16 lowercase hex digits, so
 * names sort by group, then domain, then generation. A persona's key group
 * spans several quota domains (its app data and its folders); each domain
 * has its own versions, named by its id on the origin volume. */
#define TESSERA_VERSION_NAME_LEN 57u
void tessera_version_name(uint64_t group, uint64_t domain,
        uint64_t generation, char out[TESSERA_VERSION_NAME_LEN]);
/* 1 when `name` is exactly such a name (group and domain nonzero). */
int  tessera_version_name_parse(const char *name, size_t len,
        uint64_t *group, uint64_t *domain, uint64_t *generation);

/* Edit a GC root list (tessera-fs.md §15.4): copy the roots of `old` (NULL:
 * none) into `b`, an empty GC_ROOT_LIST builder, with `add` (NULL: none) in
 * its name's place and the root named (drop, drop_len) (NULL: none) left out.
 * TESSERA_EEXIST: add's name is taken; TESSERA_ENOENT: no root is named
 * drop (b is then a copy, plus add); TESSERA_ETOOBIG: the list is full. */
int  tessera_gc_roots_edit(const tessera_manifest_parser_t *old,
         const tessera_gc_root_t *add, const char *drop, size_t drop_len,
         tessera_manifest_builder_t *b);

/* The same copy without any VERSION root of `group` (a crypto-erase of
 * the group); *dropped counts them. */
int  tessera_gc_roots_drop_group(const tessera_manifest_parser_t *old,
         uint64_t group, tessera_manifest_builder_t *b, uint32_t *dropped);

typedef struct {
	uint64_t generation;
	uint64_t created_at_ns;
	uint8_t  set[32];        /* the version's INODE_SET id */
} tessera_version_root_t;
/* The VERSION roots of (group, domain) in list `p` (NULL: none), newest
 * first: the newest min(cap, *n) go in out, *n gets how many there are.
 * TESSERA_ECORRUPT for a malformed root or name. */
int  tessera_version_roots(const tessera_manifest_parser_t *p,
         uint64_t group, uint64_t domain, tessera_version_root_t *out,
         uint32_t cap, uint32_t *n);
/* The domains `group` has versions of in `p`, ascending: the first
 * min(cap, *n) go in out, *n gets how many there are. */
int  tessera_version_domains(const tessera_manifest_parser_t *p,
         uint64_t group, uint64_t *out, uint32_t cap, uint32_t *n);

/* ── a version restored (backup.md §11.1, B1) ──────────────────────── */

/* A rebuilt directory manifest, sealed, for the restore's store (pending
 * until the restore commits, as tessera_ss_receive's). */
typedef int (*tessera_vr_store_fn)(void *ctx, const tessera_hash_t id,
        const uint8_t *sealed, size_t len);

/* A rebuilt directory's nodes are walked by recursion, about 420 bytes of
 * stack a level, so the depth is kept within a kernel stack: 8 levels of
 * B-tree nodes of fanout 32..64 hold 10^13 names; a deeper tree can only be
 * made by hand and is refused (ELOOP). */
#define TESSERA_RESTORE_DIR_DEPTH   8u
#define TESSERA_RESTORE_DIR_ENTRIES 65536u   /* entries in one node */

typedef struct {
	const tessera_ss_walk_t        *w;   /* keys, fetch, max_nodes per dir */
	const tessera_version_t        *v;   /* loaded and checked */
	const tessera_restore_policy_t *policy;
	uint64_t            root_to;     /* the restore's directory */
	uint64_t            first_free;  /* first reserved number */
	uint64_t            ino_limit;   /* largest number the volume takes */
	tessera_vr_store_fn store;
	void               *ctx;
	uint64_t            root_parent;  /* root_to's own parent directory */
	uint64_t            quota_domain; /* the target's domain, for every
	                                   * record (the version's is the
	                                   * origin's) */
} tessera_version_restore_t;

/* VR-L1: first_free is a user number, the reserved range ends at or below
 * ino_limit (<= UINT32_MAX: numbers are 32-bit in the volume) without
 * wrapping, and root_to is outside it. */
int tessera_version_restore_check(const tessera_version_restore_t *r);

/* Record `i` of v as the restore writes it: its new number, recounted
 * nlink, a directory's parent renumbered (the root's is root_parent; any
 * other kind's is 0), the target's quota domain, cleaned
 * (tessera_inode_restore_clean), a symlink's target
 * checked, and a directory's manifest rebuilt in the same shape (flat,
 * 2L, B-tree; keys kept) with the new numbers, each node sealed into
 * `store`. Entries for dropped types go; names are checked (VR-L2: no
 * empty, ".", "..", '/', NUL, overlong or repeated name); an entry hashed
 * outside the range its parent routes to is refused. ENOENT for a dropped
 * record. */
int tessera_version_restore_record(const tessera_version_restore_t *r,
        uint32_t i, tessera_inode_record_t *out);

#ifdef __cplusplus
}
#endif

#endif /* TESSERA_SEALSEND_H_ */
