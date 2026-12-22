/*
 * Tests for the volume layer (mkfs + open).
 *
 *   1. format → open → fields match the requested layout.
 *   2. open without prior format → ECORRUPT.
 *   3. dual-superblock recovery: corrupt SB-A, SB-B picks up.
 *   4. dual-superblock recovery: corrupt SB-B, SB-A picks up.
 *   5. dual corruption → ECORRUPT.
 *   6. extent root reachable: open the free-extent tree at the root
 *      published in the SB and verify it advertises the expected
 *      pack-zone size.
 *   7. inode + pack-registry roots reachable: open with the published
 *      key/value sizes; cursor walks to empty.
 */

#include "tessera/volume.h"
#include "tessera/btree.h"
#include "tessera/codec.h"
#include "tessera/error.h"
#include "tessera/extent.h"
#include "tessera/format.h"
#include "tessera/reader.h"

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures = 0;
#define CHECK(cond) do {                                                 \
	if (!(cond)) {                                                   \
		fprintf(stderr, "FAIL %s:%d: %s\n",                      \
		    __FILE__, __LINE__, #cond);                          \
		failures++;                                              \
	}                                                                \
} while (0)

/* ── memory-backed disk ──────────────────────────────────────────── */

#define MAX_SECTORS 4096

struct mem_disk {
	uint8_t  blocks[MAX_SECTORS][4096];
	uint8_t  used[MAX_SECTORS];
	uint64_t next_sector;
};

static int md_read(void *ctx, uint64_t s, uint8_t *o) {
	struct mem_disk *d = ctx;
	if (s >= MAX_SECTORS || !d->used[s]) return -1;
	memcpy(o, d->blocks[s], 4096); return 0;
}
static int md_write(void *ctx, uint64_t s, const uint8_t *b) {
	struct mem_disk *d = ctx;
	if (s >= MAX_SECTORS) return -1;
	memcpy(d->blocks[s], b, 4096); d->used[s] = 1; return 0;
}
static int md_alloc(void *ctx, uint64_t n, uint64_t *o) {
	struct mem_disk *d = ctx;
	if (n != 1) return -1;
	for (uint64_t i = d->next_sector; i < MAX_SECTORS; i++) {
		if (!d->used[i]) { d->used[i] = 1; d->next_sector = i + 1;
		    *o = i; return 0; }
	}
	return -1;
}
static int md_free(void *ctx, uint64_t s, uint64_t n) {
	struct mem_disk *d = ctx;
	if (n != 1 || s >= MAX_SECTORS) return -1;
	d->used[s] = 0;
	if (s < d->next_sector) d->next_sector = s;
	return 0;
}

static tessera_block_io_t
mk_io(struct mem_disk *d)
{
	tessera_block_io_t io = {
		.read_block  = md_read,  .write_block = md_write,
		.alloc       = md_alloc, .free        = md_free,
		.ctx         = d,
	};
	return io;
}

/* ── tests ───────────────────────────────────────────────────────── */

static void
test_format_open_round_trip(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);

	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 2048;
	opts.journal_sectors = 64;
	for (int i = 0; i < 16; i++) opts.volume_uuid[i] = (uint8_t)(0x10 + i);

	CHECK(tessera_volume_format(&io, &opts) == TESSERA_OK);

	tessera_volume_t *v = NULL;
	CHECK(tessera_volume_open(&io, &v) == TESSERA_OK);
	CHECK(v != NULL);
	CHECK(tessera_volume_total_sectors(v) == 2048);
	CHECK(tessera_volume_generation(v)    == 1);
	CHECK(tessera_volume_journal_start(v) == 4);
	CHECK(tessera_volume_journal_length(v) == 64);

	const uint8_t *u = tessera_volume_uuid(v);
	for (int i = 0; i < 16; i++) CHECK(u[i] == (uint8_t)(0x10 + i));

	const uint64_t expect_pack_start = 4 + 64 + TESSERA_METADATA_ZONE_SECTORS;
	CHECK(tessera_volume_inode_root(v) >= 4 + 64);
	CHECK(tessera_volume_pack_registry_root(v) >= 4 + 64);
	CHECK(tessera_volume_free_extent_root(v) >= 4 + 64);
	CHECK(tessera_volume_inode_root(v) < expect_pack_start);
	CHECK(tessera_volume_pack_registry_root(v) < expect_pack_start);
	CHECK(tessera_volume_free_extent_root(v) < expect_pack_start);

	tessera_volume_close(v);
	free(d);
}

/* A backup disk's flag is set only when asked for, and nothing else is let
 * through the features field. */
static void
test_backup_feature(void)
{
	for (int want = 0; want < 3; want++) {
		struct mem_disk *d = calloc(1, sizeof *d);
		d->next_sector = 1;
		tessera_block_io_t io = mk_io(d);
		tessera_format_opts_t opts;
		memset(&opts, 0, sizeof opts);
		opts.total_sectors = 2048;
		opts.journal_sectors = 64;
		opts.features = want == 0 ? 0 : want == 1 ?
		    TESSERA_FEATURE_BACKUP : (1u << 30);
		CHECK(tessera_volume_format(&io, &opts) == TESSERA_OK);
		tessera_volume_t *v = NULL;
		CHECK(tessera_volume_open(&io, &v) == TESSERA_OK);
		if (v != NULL) {
			uint32_t f = tessera_volume_feature_flags(v);
			CHECK(((f & TESSERA_FEATURE_BACKUP) != 0) == (want == 1));
			CHECK((f & (1u << 30)) == 0);
			tessera_volume_close(v);
		}
		free(d);
	}
}

static void
test_open_without_format(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	tessera_block_io_t io = mk_io(d);
	tessera_volume_t *v = NULL;
	CHECK(tessera_volume_open(&io, &v) == TESSERA_ECORRUPT);
	CHECK(v == NULL);
	free(d);
}

static void
test_sb_a_corruption(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	/* Must exceed journal + TESSERA_METADATA_ZONE_SECTORS (1024) +
	 * room for the seed pack — 1024 total stopped being formattable
	 * when the metadata reserve grew. */
	opts.total_sectors = 2048;
	opts.journal_sectors = 32;
	CHECK(tessera_volume_format(&io, &opts) == TESSERA_OK);

	/* Damage SB-A; SB-B should cover. */
	d->blocks[0][20] ^= 0xff;

	tessera_volume_t *v = NULL;
	CHECK(tessera_volume_open(&io, &v) == TESSERA_OK);
	CHECK(tessera_volume_total_sectors(v) == 2048);
	tessera_volume_close(v);
	free(d);
}

static void
test_sb_b_corruption(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 2048;
	opts.journal_sectors = 32;
	tessera_volume_format(&io, &opts);

	d->blocks[1][30] ^= 0x01;
	tessera_volume_t *v = NULL;
	CHECK(tessera_volume_open(&io, &v) == TESSERA_OK);
	tessera_volume_close(v);
	free(d);
}

static void
test_dual_corruption(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 2048;
	opts.journal_sectors = 32;
	tessera_volume_format(&io, &opts);

	d->blocks[0][20] ^= 0xff;
	d->blocks[1][30] ^= 0x01;
	tessera_volume_t *v = NULL;
	CHECK(tessera_volume_open(&io, &v) == TESSERA_ECORRUPT);
	free(d);
}

static void
test_free_extent_tree_reachable(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 4000;
	opts.journal_sectors = 64;
	tessera_volume_format(&io, &opts);

	tessera_volume_t *v = NULL;
	tessera_volume_open(&io, &v);

	/* Open the published free-extent tree and add up the lengths. */
	tessera_extent_alloc_t *ea = tessera_extent_open(&io,
	    tessera_volume_free_extent_root(v));
	CHECK(ea != NULL);

	/* Format publishes the root dir's empty manifest into an initial
	 * pack (5 sectors today), consumed from the front of the data
	 * zone. Bound rather than pin the pack size so header/framing
	 * drift doesn't rot this test again. */
	const uint64_t metadata_end = 4 + 64 + TESSERA_METADATA_ZONE_SECTORS;
	const uint64_t zone = 4000 - metadata_end;
	uint64_t fb = tessera_extent_free_blocks(ea);
	CHECK(fb < zone && fb >= zone - 64);
	CHECK(tessera_extent_largest_free_run(ea) == fb);

	tessera_extent_close(ea);
	tessera_volume_close(v);
	free(d);
}

static void
test_inode_and_pack_roots_reachable(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 2048;
	opts.journal_sectors = 32;
	tessera_volume_format(&io, &opts);

	tessera_volume_t *v = NULL;
	tessera_volume_open(&io, &v);

	/* mkfs seeds inode 2 (root dir); the inode tree is non-empty. */
	tessera_btree_t *inode_tree = tessera_btree_open(&io,
	    tessera_volume_inode_root(v),
	    /*kind*/ 0, /*key*/ 4, /*value*/ TESSERA_INODE_RECORD_SIZE);
	CHECK(inode_tree != NULL);
	tessera_btree_cursor_t *c = tessera_btree_seek_first(inode_tree);
	CHECK(c != NULL);
	uint8_t k[4]; uint8_t val[TESSERA_INODE_RECORD_SIZE];
	CHECK(tessera_btree_cursor_get(c, k, val) == TESSERA_OK);
	/* First entry is inode 2 (TESSERA_INODE_ROOT_DIR), big-endian key. */
	CHECK(k[0] == 0 && k[1] == 0 && k[2] == 0 && k[3] == 2);
	CHECK(tessera_btree_cursor_next(c) == TESSERA_ENOENT);
	tessera_btree_cursor_free(c);
	tessera_btree_close(inode_tree);

	tessera_btree_t *pack_tree = tessera_btree_open(&io,
	    tessera_volume_pack_registry_root(v),
	    /*kind*/ 1, /*key*/ 16, /*value*/ TESSERA_REGISTRY_ENTRY_SIZE);
	CHECK(pack_tree != NULL);
	tessera_btree_cursor_t *c2 = tessera_btree_seek_first(pack_tree);
	CHECK(c2 != NULL);
	uint8_t pk[16]; uint8_t pv[TESSERA_REGISTRY_ENTRY_SIZE];
	/* Format registers exactly one pack: the root dir's empty
	 * DIRECTORY manifest. */
	CHECK(tessera_btree_cursor_get(c2, pk, pv) == TESSERA_OK);
	CHECK(tessera_btree_cursor_next(c2) == TESSERA_ENOENT);
	tessera_btree_cursor_free(c2);
	tessera_btree_close(pack_tree);

	tessera_volume_close(v);
	free(d);
}

/*
 * The superblock's CRC proves it is the one written, not that its regions
 * make sense. A pack zone over the journal (or superblocks, or past the end)
 * hands those sectors to the free-extent allocator, and the next pack write
 * overwrites them. Each mutation is re-encoded so the CRC is valid.
 */
static void
test_layout_checked(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 2048;
	opts.journal_sectors = 64;
	CHECK(tessera_volume_format(&io, &opts) == TESSERA_OK);

	uint8_t blk[4096];
	tessera_superblock_t good;
	CHECK(md_read(d, 0, blk) == 0);
	CHECK(tessera_decode_superblock(blk, &good) == TESSERA_OK);
	uint64_t lo = 0, hi = 0;
	CHECK(tessera_superblock_layout(&good, 0, &lo, &hi) == TESSERA_OK);
	CHECK(lo == good.pack_zone_start && hi == 2048);
	CHECK(tessera_superblock_layout(&good, 2048, NULL, NULL) == TESSERA_OK);
	CHECK(tessera_superblock_layout(&good, 2047, NULL, NULL) == TESSERA_ECORRUPT);

	struct { const char *what; size_t off; uint64_t v; } bad[] = {
#define F(f) offsetof(tessera_superblock_t, f)
		{ "zone over journal",  F(pack_zone_start), 10 },
		{ "zone over SB",       F(pack_zone_start), 0 },
		{ "zone past end",      F(pack_zone_length), 2048 },
		{ "zone wraps",         F(pack_zone_length), UINT64_MAX - 5 },
		{ "journal over SB-B",  F(journal_start), 1 },
		{ "journal past end",   F(journal_length), 4096 },
		{ "reserve in journal", F(meta_reserve_start), 5 },
		{ "bump past reserve",  F(meta_reserve_bump), 2048 },
		/* the exact boundaries: one sector of overlap or overrun */
		{ "reserve 1 into journal", F(meta_reserve_start), 4 + 64 - 1 },
		{ "zone 1 into reserve",    F(pack_zone_start),
		  4 + 64 + TESSERA_METADATA_ZONE_SECTORS - 1 },
		{ "zone 1 past end",        F(pack_zone_length),
		  2048 - (4 + 64 + TESSERA_METADATA_ZONE_SECTORS) + 1 },
		{ "bump 1 past reserve",    F(meta_reserve_bump),
		  4 + 64 + TESSERA_METADATA_ZONE_SECTORS + 1 },
		{ "journal 1 into SB-B",    F(journal_start), 1 },
#undef F
	};
	/* and the same boundaries one sector the other way are accepted */
	CHECK(good.meta_reserve_start == 4 + 64);
	CHECK(good.pack_zone_start == 4 + 64 + TESSERA_METADATA_ZONE_SECTORS);
	CHECK(good.pack_zone_start + good.pack_zone_length == 2048);
	{
		tessera_superblock_t sb = good;
		uint64_t me = good.meta_reserve_start + good.meta_reserve_length;
		memcpy((uint8_t *)&sb + offsetof(tessera_superblock_t,
		    meta_reserve_bump), &me, 8);
		CHECK(tessera_superblock_layout(&sb, 0, NULL, NULL) == TESSERA_OK);
		uint64_t two = 2;   /* journal right after SB-B */
		memcpy((uint8_t *)&sb + offsetof(tessera_superblock_t,
		    journal_start), &two, 8);
		CHECK(tessera_superblock_layout(&sb, 0, NULL, NULL) == TESSERA_OK);
	}
	for (size_t i = 0; i < sizeof bad / sizeof bad[0]; i++) {
		tessera_superblock_t sb = good;
		memcpy((uint8_t *)&sb + bad[i].off, &bad[i].v, 8);
		if (tessera_superblock_layout(&sb, 0, NULL, NULL) != TESSERA_ECORRUPT) {
			fprintf(stderr, "FAIL layout accepted: %s\n", bad[i].what);
			failures++;
		}
		/* and volume_open refuses it once written with a good CRC */
		uint8_t enc[4096];
		CHECK(tessera_encode_superblock(&sb, enc) == TESSERA_OK);
		md_write(d, 0, enc);
		md_write(d, 1, enc);
		tessera_volume_t *v = NULL;
		CHECK(tessera_volume_open(&io, &v) == TESSERA_ECORRUPT);
		CHECK(v == NULL);
	}
	free(d);
}

/* An incompat bit this code doesn't know (here bit 1, which
 * tessera-encryption.md reserves for SEALED) must be refused by the
 * volume layer and by the read-only reader the loader and capsa-fuse use,
 * so a sealed stick is never decoded by code that can't authenticate it. */
static void
test_unknown_incompat_refused(void)
{
	struct mem_disk *d = calloc(1, sizeof *d);
	d->next_sector = 1;
	tessera_block_io_t io = mk_io(d);
	tessera_format_opts_t opts;
	memset(&opts, 0, sizeof opts);
	opts.total_sectors = 2048;
	opts.journal_sectors = 64;
	CHECK(tessera_volume_format(&io, &opts) == TESSERA_OK);

	for (uint64_t s = 0; s < 2; s++) {
		tessera_superblock_t sb;
		CHECK(tessera_decode_superblock(d->blocks[s], &sb) == TESSERA_OK);
		sb.incompat_flags |= 1u << 1;
		CHECK(tessera_encode_superblock(&sb, d->blocks[s]) == TESSERA_OK);
	}
	tessera_volume_t *v = NULL;
	CHECK(tessera_volume_open(&io, &v) == TESSERA_EINCOMPAT);
	CHECK(v == NULL);
	CHECK(tessera_reader_open(&io) == NULL);
	free(d);
}

int
main(void)
{
	printf("test_volume: format + open + dual-SB recovery + tree reachability\n");
	test_format_open_round_trip();
	test_open_without_format();
	test_backup_feature();
	test_sb_a_corruption();
	test_sb_b_corruption();
	test_dual_corruption();
	test_free_extent_tree_reachable();
	test_inode_and_pack_roots_reachable();
	test_layout_checked();
	test_unknown_incompat_refused();
	if (failures > 0) {
		fprintf(stderr, "%d failure(s)\n", failures);
		return 1;
	}
	printf("ok\n");
	return 0;
}
