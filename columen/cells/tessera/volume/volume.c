/*
 * Tessera volumes for the tests of columen/cells/tessera, by the C core that
 * Atrium's kernel module and tools are built from: whatever the cell gets
 * wrong isn't wrong here in the same way.
 *
 *   volume make IMAGE MIB sha256|blake3 < PLAN
 *   volume dump IMAGE [PATH]
 *
 * PLAN, words with spaces between them:
 *   file INO MODE MTIME none|inline|list|tree CHUNK FANOUT DATA
 *       the bytes of the host's file DATA. Chunks that are all noughts
 *       become holes.
 *   link INO MTIME DATA
 *   dir INO MTIME flat|two|tree COUNT, then COUNT times: INO NAME-IN-HEX
 *   raw INO MODE MTIME SIZE DATA
 *       DATA is the manifest itself, whatever it is.
 *   blob DATA
 *   pack PIECES
 *       What came since the last one goes into a pack, which lies on the
 *       disk in so many pieces.
 *   index good|stale
 *       A table of blobs; a stale one is wrong for every one of them.
 * Inode 2 is the root and has to be a dir.
 *
 * `dump` says what the boot loader's reader finds: for each path, depth
 * first, its length (u32), it, the mode (u32), the time and the size (u64),
 * and the bytes of a file or link.
 */
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "tessera/btree.h"
#include "tessera/codec.h"
#include "tessera/crc.h"
#include "tessera/error.h"
#include "tessera/extent.h"
#include "tessera/format.h"
#include "tessera/hash.h"
#include "tessera/manifest.h"
#include "tessera/pack.h"
#include "tessera/reader.h"
#include "tessera/volume.h"

#define SEC TESSERA_SECTOR_SIZE
#define NEED(x) \
	do { \
		if (!(x)) { \
			fprintf(stderr, "volume: line %d: %s\n", __LINE__, #x); \
			exit(1); \
		} \
	} while (0)

static int fd;
/* The metadata reserve: what is next, its end, and what was given back of
 * what isn't from before, which the older superblock still has. */
static uint64_t first_node, next_node, end_node;
static uint64_t *given_back;
static size_t n_given_back, room_given_back;

static int
get(void *c, uint64_t s, uint8_t *b)
{
	(void)c;
	return pread(fd, b, SEC, (off_t)(s * SEC)) == SEC ? 0 : -1;
}
static int
put(void *c, uint64_t s, const uint8_t *b)
{
	(void)c;
	return pwrite(fd, b, SEC, (off_t)(s * SEC)) == SEC ? 0 : -1;
}
static int
node_alloc(void *c, uint64_t n, uint64_t *out)
{
	(void)c;
	if (n == 1 && n_given_back > 0) {
		*out = given_back[--n_given_back];
		return 0;
	}
	if (next_node + n > end_node)
		return -1;
	*out = next_node;
	next_node += n;
	return 0;
}
static int
node_free(void *c, uint64_t s, uint64_t n)
{
	(void)c;
	for (; n > 0; n--, s++) {
		if (s < first_node)
			continue;
		if (n_given_back == room_given_back) {
			room_given_back = room_given_back * 2 + 64;
			given_back = realloc(given_back,
			    room_given_back * sizeof *given_back);
			NEED(given_back);
		}
		given_back[n_given_back++] = s;
	}
	return 0;
}

static tessera_block_io_t io = { .read_block = get, .write_block = put,
    .alloc = node_alloc, .free = node_free };

static uint32_t alg;
static tessera_btree_t *inodes, *packs;
static uint64_t inode_root, pack_root;
static tessera_extent_alloc_t *space;

/* The blobs of the pack at hand, and all there ever were. */
static tessera_pack_builder_t *pack;
static uint32_t in_pack, n_pack;
struct blob {
	tessera_hash_t hash;
	uint32_t pack;
};
static struct blob *blobs;
static size_t n_blobs, room_blobs;

static void
pack_name(uint32_t n, uint8_t id[16])
{
	/* Spread, so that their order isn't that of their making. */
	uint32_t mixed = n * 2654435761u;
	memset(id, 0x5a, 16);
	memcpy(id, &mixed, 4);
	memcpy(id + 4, &n, 4);
}

static void
blob(const uint8_t *b, size_t len, uint32_t flags, tessera_hash_t out)
{
	tessera_content_hash(alg, b, len, out);
	for (size_t i = 0; i < n_blobs; i++)
		if (memcmp(blobs[i].hash, out, 32) == 0)
			return;
	if (n_blobs == room_blobs) {
		room_blobs = room_blobs * 2 + 64;
		blobs = realloc(blobs, room_blobs * sizeof *blobs);
		NEED(blobs);
	}
	if (pack == NULL) {
		uint8_t id[16];
		pack_name(++n_pack, id);
		pack = tessera_pack_begin(2, id, 1);
		NEED(pack);
	}
	memcpy(blobs[n_blobs].hash, out, 32);
	blobs[n_blobs++].pack = n_pack;
	NEED(tessera_pack_add_blob(pack, out, b, (uint32_t)len, flags) == 0);
	in_pack++;
}

static void
manifest(tessera_manifest_builder_t *m, tessera_hash_t out)
{
	size_t len = 0;
	NEED(m);
	(void)tessera_manifest_finalize(m, NULL, 0, &len, out);
	uint8_t *b = malloc(len);
	NEED(b && tessera_manifest_finalize(m, b, len, &len, out) == 0);
	tessera_manifest_free(m);
	tessera_hash_t again;
	blob(b, len, TESSERA_BLOB_FLAG_MANIFEST, again);
	NEED(memcmp(again, out, 32) == 0);
	free(b);
}

static tessera_manifest_builder_t *
begin(tessera_manifest_kind_t kind)
{
	tessera_manifest_builder_t *m = tessera_manifest_begin(kind);
	NEED(m && tessera_manifest_set_hash_alg(m, alg) == 0);
	return m;
}

/* The pack at hand goes to the disk, in so many pieces. */
static void
flush(uint32_t pieces)
{
	if (pack == NULL)
		return;
	size_t len = 0;
	(void)tessera_pack_finalize(pack, NULL, 0, &len);
	uint8_t *b = malloc(len);
	NEED(b && tessera_pack_finalize(pack, b, len, &len) == 0);
	tessera_pack_free(pack);
	pack = NULL;
	NEED(len % SEC == 0);
	const uint64_t all = len / SEC;
	if (pieces > all)
		pieces = (uint32_t)all;

	tessera_registry_entry_t re;
	memset(&re, 0, sizeof re);
	pack_name(n_pack, re.pack_id);
	re.length_sectors = all;
	re.blob_count = in_pack;
	re.pack_kind = 2;
	re.total_bytes = len;
	re.flags = TESSERA_REGISTRY_FLAG_SEALED;
	in_pack = 0;

	uint64_t *start = calloc(pieces, sizeof *start);
	uint64_t *length = calloc(pieces, sizeof *length);
	uint64_t *gap = calloc(pieces, sizeof *gap);
	NEED(start && length && gap);
	uint64_t done = 0;
	for (uint32_t i = 0; i < pieces; i++) {
		length[i] = (all - done) / (pieces - i);
		NEED(tessera_extent_alloc(space, length[i], &start[i]) == 0);
		NEED(tessera_extent_alloc(space, 1, &gap[i]) == 0);
		for (uint64_t s = 0; s < length[i]; s++)
			NEED(put(NULL, start[i] + s, b + (done + s) * SEC) == 0);
		done += length[i];
	}
	for (uint32_t i = 0; i < pieces; i++)
		NEED(tessera_extent_free(space, gap[i], 1) == 0);
	re.start_sector = start[0];
	if (pieces > 1) {
		uint64_t next = 0;
		uint32_t n = (pieces - 1) / TESSERA_PEL_MAX_EXTENTS + 1;
		while (n-- > 0) {
			tessera_pack_extent_list_t l;
			memset(&l, 0, sizeof l);
			uint32_t first = n * TESSERA_PEL_MAX_EXTENTS;
			l.magic = TESSERA_PEL_MAGIC;
			l.version = 1;
			l.next_pel_sector = next;
			for (uint32_t i = first; i < pieces &&
			    i - first < TESSERA_PEL_MAX_EXTENTS; i++) {
				l.extents[i - first].start_sector = start[i];
				l.extents[i - first].length_sectors = length[i];
				l.extent_count++;
			}
			l.total_length = first == 0 ? all : 0;
			l.crc32 = tessera_crc32((const uint8_t *)&l,
			    offsetof(tessera_pack_extent_list_t, crc32));
			NEED(tessera_extent_alloc(space, 1, &next) == 0);
			NEED(put(NULL, next, (const uint8_t *)&l) == 0);
		}
		re.start_sector = next;
		re.flags |= TESSERA_REGISTRY_FLAG_MULTI_EXTENT;
	}
	NEED(tessera_btree_put(packs, re.pack_id, &re, &pack_root) == 0);
	free(start);
	free(length);
	free(gap);
	free(b);
}

static void
inode(uint32_t ino, uint32_t mode, uint64_t mtime, uint64_t size,
    const tessera_hash_t hash)
{
	tessera_inode_record_t r;
	uint8_t key[4] = { (uint8_t)(ino >> 24), (uint8_t)(ino >> 16),
	    (uint8_t)(ino >> 8), (uint8_t)ino };
	memset(&r, 0, sizeof r);
	r.inode_no = ino;
	r.gen = 1;
	r.mode = mode;
	r.mtime_ns = r.ctime_ns = r.atime_ns = r.btime_ns = mtime;
	r.size = size;
	/* That of a file is counted by those who name it. */
	r.nlink = (mode & 0170000) == 0040000 ? 2 : 0;
	memcpy(r.manifest_hash, hash, 32);
	NEED(tessera_btree_put(inodes, key, &r, &inode_root) == 0);
}

/* This directory has a name for that inode. */
static void
named(uint32_t directory, uint32_t ino)
{
	tessera_inode_record_t r;
	uint8_t key[4] = { (uint8_t)(ino >> 24), (uint8_t)(ino >> 16),
	    (uint8_t)(ino >> 8), (uint8_t)ino };
	if (tessera_btree_get(inodes, key, &r) != 0)
		return;
	if ((r.mode & 0170000) == 0040000)
		r.parent_dir_inode = directory;
	else
		r.nlink++;
	NEED(tessera_btree_put(inodes, key, &r, &inode_root) == 0);
}

static uint8_t *
load(const char *path, size_t *len)
{
	struct stat st;
	int f = open(path, O_RDONLY);
	NEED(f >= 0 && fstat(f, &st) == 0);
	uint8_t *b = malloc((size_t)st.st_size + 1);
	NEED(b);
	*len = 0;
	while (*len < (size_t)st.st_size) {
		ssize_t n = read(f, b + *len, (size_t)st.st_size - *len);
		NEED(n > 0);
		*len += (size_t)n;
	}
	b[*len] = 0;
	close(f);
	return b;
}

static int
is_noughts(const uint8_t *b, size_t n)
{
	while (n > 0)
		if (b[--n] != 0)
			return 0;
	return 1;
}

/* The chunks from `from` to `end`, as a list. */
static void
list(const uint8_t *b, size_t from, size_t end, size_t chunk,
    tessera_hash_t out)
{
	tessera_manifest_builder_t *m = begin(TESSERA_MFT_CHUNK_LIST);
	for (size_t at = from; at < end; at += chunk) {
		size_t n = end - at < chunk ? end - at : chunk;
		tessera_hash_t h;
		uint32_t flags = 0;
		memset(h, 0, sizeof h);
		if (is_noughts(b + at, n))
			flags = TESSERA_CHUNK_FLAG_ZERO_HOLE;
		else
			blob(b + at, n, TESSERA_BLOB_FLAG_CHUNK, h);
		NEED(tessera_manifest_add_chunk(m, h, at, (uint32_t)n, flags) == 0);
	}
	manifest(m, out);
}

/* A tree over so many chunks a list and lists a node, until it is one. */
static void
tree(const uint8_t *b, size_t from, size_t end, size_t chunk, size_t fanout,
    tessera_hash_t out)
{
	size_t span = chunk * fanout;
	if (end - from <= span) {
		list(b, from, end, chunk, out);
		return;
	}
	while (span * fanout < end - from)
		span *= fanout;
	tessera_manifest_builder_t *m = begin(TESSERA_MFT_CHUNK_TREE);
	for (size_t at = from; at < end; at += span) {
		tessera_hash_t h;
		tree(b, at, end - at < span ? end : at + span, chunk, fanout, h);
		NEED(tessera_manifest_add_tree_child(m, h, at) == 0);
	}
	NEED(tessera_manifest_set_logical_size(m, end) == 0);
	manifest(m, out);
}

struct name {
	uint64_t hash;
	uint64_t ino;
	size_t len;
	char bytes[TESSERA_PATH_NAME_MAX + 1];
};

static int
by_hash(const void *a, const void *b)
{
	const struct name *x = a, *y = b;
	if (x->hash != y->hash)
		return x->hash < y->hash ? -1 : 1;
	if (x->len != y->len)
		return x->len < y->len ? -1 : 1;
	return memcmp(x->bytes, y->bytes, x->len);
}

/* As the kernel module leaves them: 32 names a leaf, 64 children a node. */
static void
names_tree(const struct name *n, size_t count, tessera_hash_t out)
{
	size_t kids = count / 32 + 1, k = 0;
	tessera_hash_t *hash = calloc(kids, sizeof *hash);
	uint64_t *last = calloc(kids, sizeof *last);
	NEED(hash && last);
	for (size_t at = 0; at < count || k == 0; at += 32, k++) {
		tessera_manifest_builder_t *m = begin(TESSERA_MFT_DIRECTORY_BTREE);
		NEED(tessera_manifest_dir_btree_set_leaf(m, 1) == 0);
		for (size_t i = at; i < count && i < at + 32; i++) {
			NEED(tessera_manifest_dir_btree_add_leaf(m, n[i].hash,
			    n[i].ino, n[i].bytes, n[i].len) == 0);
			last[k] = n[i].hash;
		}
		manifest(m, hash[k]);
	}
	while (k > 1) {
		size_t up = 0;
		for (size_t at = 0; at < k; at += 64, up++) {
			tessera_manifest_builder_t *m =
			    begin(TESSERA_MFT_DIRECTORY_BTREE);
			uint64_t most = 0;
			tessera_hash_t h;
			NEED(tessera_manifest_dir_btree_set_leaf(m, 0) == 0);
			for (size_t i = at; i < k && i < at + 64; i++) {
				NEED(tessera_manifest_dir_btree_add_inner(m,
				    last[i], hash[i]) == 0);
				most = last[i];
			}
			manifest(m, h);
			memcpy(hash[up], h, 32);
			last[up] = most;
		}
		k = up;
	}
	memcpy(out, hash[0], 32);
	free(hash);
	free(last);
}

static void
names_flat(const struct name *n, size_t count, tessera_hash_t out)
{
	tessera_manifest_builder_t *m = begin(TESSERA_MFT_DIRECTORY);
	for (size_t i = 0; i < count; i++)
		NEED(tessera_manifest_add_dirent(m, n[i].ino, n[i].bytes,
		    n[i].len) == 0);
	manifest(m, out);
}

static void
names_two(const struct name *n, size_t count, tessera_hash_t out)
{
	tessera_manifest_builder_t *m = begin(TESSERA_MFT_DIRECTORY_2L);
	for (size_t at = 0; at < count; at += 20) {
		tessera_hash_t h;
		names_flat(n + at, count - at < 20 ? count - at : 20, h);
		NEED(tessera_manifest_add_dir_bucket(m, n[at].hash, h) == 0);
	}
	manifest(m, out);
}

static void
directory(void)
{
	unsigned ino;
	unsigned long long mtime;
	char form[8], hex[2 * TESSERA_PATH_NAME_MAX + 1];
	size_t count;
	tessera_hash_t h;
	NEED(scanf("%u %llu %7s %zu", &ino, &mtime, form, &count) == 4);
	struct name *n = calloc(count + 1, sizeof *n);
	NEED(n);
	for (size_t i = 0; i < count; i++) {
		unsigned long long child;
		NEED(scanf("%llu %510s", &child, hex) == 2);
		n[i].ino = child;
		n[i].len = strlen(hex) / 2;
		for (size_t j = 0; j < n[i].len; j++) {
			unsigned byte;
			NEED(sscanf(hex + 2 * j, "%2x", &byte) == 1);
			n[i].bytes[j] = (char)byte;
		}
		n[i].hash = tessera_dir_name_hash(n[i].bytes, n[i].len);
	}
	qsort(n, count, sizeof *n, by_hash);
	if (strcmp(form, "flat") == 0)
		names_flat(n, count, h);
	else if (strcmp(form, "two") == 0)
		names_two(n, count, h);
	else
		names_tree(n, count, h);
	inode(ino, 0040755, mtime, 0, h);
	for (size_t i = 0; i < count; i++)
		named(ino, (uint32_t)n[i].ino);
	free(n);
}

static void
file(void)
{
	unsigned ino, mode;
	unsigned long long mtime;
	char kind[8], path[1024];
	size_t chunk, fanout, len;
	tessera_hash_t h;
	NEED(scanf("%u %o %llu %7s %zu %zu %1023s", &ino, &mode, &mtime, kind,
	    &chunk, &fanout, path) == 7);
	uint8_t *b = load(path, &len);
	memset(h, 0, sizeof h);
	if (strcmp(kind, "inline") == 0) {
		tessera_manifest_builder_t *m = begin(TESSERA_MFT_INLINE);
		NEED(tessera_manifest_set_inline(m, b, len) == 0);
		manifest(m, h);
	} else if (strcmp(kind, "list") == 0)
		list(b, 0, len, chunk, h);
	else if (strcmp(kind, "tree") == 0)
		tree(b, 0, len, chunk, fanout, h);
	inode(ino, 0100000 | mode, mtime, len, h);
	free(b);
}

static void
symlink_(void)
{
	unsigned ino;
	unsigned long long mtime;
	char path[1024];
	size_t len;
	tessera_hash_t h;
	NEED(scanf("%u %llu %1023s", &ino, &mtime, path) == 3);
	uint8_t *b = load(path, &len);
	tessera_manifest_builder_t *m = begin(TESSERA_MFT_SYMLINK);
	NEED(tessera_manifest_set_symlink(m, (char *)b) == 0);
	manifest(m, h);
	inode(ino, 0120777, mtime, len, h);
	free(b);
}

static void
raw(int is_inode)
{
	unsigned ino = 0, mode = 0;
	unsigned long long mtime = 0, size = 0;
	char path[1024];
	size_t len;
	tessera_hash_t h;
	NEED(!is_inode ||
	    scanf("%u %o %llu %llu", &ino, &mode, &mtime, &size) == 4);
	NEED(scanf("%1023s", path) == 1);
	uint8_t *b = load(path, &len);
	blob(b, len, TESSERA_BLOB_FLAG_MANIFEST, h);
	if (is_inode)
		inode(ino, mode, mtime, size, h);
	free(b);
}

/* A file that is there already gets attributes. */
static void
attributes(void)
{
	unsigned ino;
	char path[1024];
	size_t len;
	tessera_inode_record_t r;
	NEED(scanf("%u %1023s", &ino, path) == 2);
	uint8_t key[4] = { (uint8_t)(ino >> 24), (uint8_t)(ino >> 16),
	    (uint8_t)(ino >> 8), (uint8_t)ino };
	uint8_t *b = load(path, &len);
	NEED(tessera_btree_get(inodes, key, &r) == 0);
	blob(b, len, TESSERA_BLOB_FLAG_MANIFEST, r.xattr_hash);
	NEED(tessera_btree_put(inodes, key, &r, &inode_root) == 0);
	free(b);
}

static int
make(const char *mib, const char *name)
{
	tessera_format_opts_t o;
	memset(&o, 0, sizeof o);
	o.total_sectors = strtoull(mib, NULL, 10) * 256;
	alg = strcmp(name, "blake3") == 0 ? TESSERA_HASH_ALG_BLAKE3_256
	                                  : TESSERA_HASH_ALG_SHA256;
	o.hash_alg = alg;
	memset(o.volume_uuid, 0x33, 16);
	NEED(ftruncate(fd, (off_t)(o.total_sectors * SEC)) == 0);
	NEED(tessera_volume_format(&io, &o) == 0);

	tessera_volume_t *v = NULL;
	NEED(tessera_volume_open(&io, &v) == 0);
	first_node = next_node = tessera_volume_meta_reserve_bump(v);
	end_node = tessera_volume_meta_reserve_start(v) +
	    tessera_volume_meta_reserve_length(v);
	inode_root = tessera_volume_inode_root(v);
	pack_root = tessera_volume_pack_registry_root(v);
	inodes = tessera_btree_open(&io, inode_root, TESSERA_BTREE_KIND_INODE, 4,
	    sizeof(tessera_inode_record_t));
	packs = tessera_btree_open(&io, pack_root, TESSERA_BTREE_KIND_PACK_REG,
	    16, sizeof(tessera_registry_entry_t));
	space = tessera_extent_open(&io, tessera_volume_free_extent_root(v));
	NEED(inodes && packs && space);

	uint64_t index_root = 0;
	int snapshot = 0;
	char word[16];
	while (scanf("%15s", word) == 1) {
		if (strcmp(word, "file") == 0)
			file();
		else if (strcmp(word, "link") == 0)
			symlink_();
		else if (strcmp(word, "raw") == 0)
			raw(1);
		else if (strcmp(word, "blob") == 0)
			raw(0);
		else if (strcmp(word, "dir") == 0)
			directory();
		else if (strcmp(word, "attributes") == 0)
			attributes();
		else if (strcmp(word, "snapshot") == 0)
			snapshot = 1;
		else if (strcmp(word, "pack") == 0) {
			unsigned pieces;
			NEED(scanf("%u", &pieces) == 1 && pieces > 0);
			flush(pieces);
		} else {
			NEED(strcmp(word, "index") == 0 && scanf("%7s", word) == 1);
			int stale = strcmp(word, "stale") == 0;
			flush(1);
			tessera_btree_t *t = tessera_btree_create(&io,
			    TESSERA_BTREE_KIND_BLOB_INDEX, 32, 16, &index_root);
			NEED(t);
			for (size_t i = 0; i < n_blobs; i++) {
				uint8_t id[16];
				uint32_t in = blobs[i].pack;
				if (stale)
					in = i % 2 ? in % n_pack + 1 : n_pack + 9;
				pack_name(in, id);
				NEED(tessera_btree_put(t, blobs[i].hash, id,
				    &index_root) == 0);
			}
		}
	}
	flush(1);

	tessera_commit_roots_t r;
	memset(&r, 0, sizeof r);
	r.inode_root = inode_root;
	r.pack_registry_root = pack_root;
	NEED(tessera_extent_flush_via(space, &io, &r.free_extent_root) == 0);
	r.quota_tree_root = tessera_volume_quota_tree_root(v);
	r.snapshots_root = tessera_volume_snapshots_root(v);
	if (snapshot) {
		tessera_snapshot_record_t s;
		uint8_t key[8] = {0, 0, 0, 0, 0, 0, 0, 1};
		memset(&s, 0, sizeof s);
		s.generation = 1;
		s.inode_root = inode_root;
		s.pack_registry_root = pack_root;
		s.free_extent_root = r.free_extent_root;
		tessera_btree_t *t = tessera_btree_create(&io,
		    TESSERA_BTREE_KIND_SNAPSHOT, sizeof key, sizeof s,
		    &r.snapshots_root);
		NEED(t);
		NEED(tessera_btree_put(t, key, &s, &r.snapshots_root) == 0);
	}
	r.meta_reserve_bump = next_node;
	r.next_inode_no = 1000000;
	r.blob_index_root = index_root;
	/* This writes both superblocks, for repairs. The kernel module writes
	 * one, and so the other stays as it was. */
	uint8_t older[SEC];
	NEED(get(NULL, 1, older) == 0);
	NEED(tessera_volume_commit_roots(v, &r) == 0);
	NEED(put(NULL, 1, older) == 0);
	NEED(fsync(fd) == 0);
	return 0;
}

static tessera_reader_t *reader;

struct each {
	const char *path;
	size_t len;
};
static void dump(uint64_t ino, const char *path, size_t len);

static int
one(void *ctx, uint64_t child, const char *name, uint16_t nlen)
{
	const struct each *e = ctx;
	char *path = malloc(e->len + nlen + 1);
	size_t len = e->len;
	NEED(path);
	memcpy(path, e->path, len);
	if (len > 0)
		path[len++] = '/';
	memcpy(path + len, name, nlen);
	dump(child, path, len + nlen);
	free(path);
	return 0;
}

static void
dump(uint64_t ino, const char *path, size_t len)
{
	uint32_t mode, n = (uint32_t)len;
	uint64_t size, mtime;
	NEED(tessera_reader_stat_ex(reader, (uint32_t)ino, &mode, &size, &mtime,
	    NULL, NULL) == 0);
	fwrite(&n, 4, 1, stdout);
	fwrite(path, 1, len, stdout);
	fwrite(&mode, 4, 1, stdout);
	fwrite(&mtime, 8, 1, stdout);
	fwrite(&size, 8, 1, stdout);
	if ((mode & S_IFMT) == S_IFDIR) {
		struct each e = { path, len };
		NEED(tessera_reader_foreach(reader, (uint32_t)ino, one, &e) == 0);
		return;
	}
	uint8_t *b = malloc(1 << 20);
	NEED(b);
	for (uint64_t at = 0; at < size;) {
		size_t got = 0;
		NEED(tessera_reader_pread(reader, (uint32_t)ino, at, b, 1 << 20,
		    &got) == 0 && got > 0);
		fwrite(b, 1, got, stdout);
		at += got;
	}
	free(b);
}

int
main(int argc, char **argv)
{
	if (argc == 5 && strcmp(argv[1], "make") == 0) {
		fd = open(argv[2], O_RDWR | O_CREAT | O_TRUNC, 0644);
		NEED(fd >= 0);
		return make(argv[3], argv[4]);
	}
	if ((argc == 3 || argc == 4) && strcmp(argv[1], "dump") == 0) {
		uint32_t ino = 2;
		fd = open(argv[2], O_RDONLY);
		NEED(fd >= 0);
		reader = tessera_reader_open(&io);
		NEED(reader);
		if (argc == 4)
			NEED(tessera_reader_lookup(reader, argv[3], &ino, NULL,
			    NULL) == 0);
		dump(ino, "", 0);
		return fflush(stdout) == 0 ? 0 : 1;
	}
	fprintf(stderr, "usage: volume make IMAGE MIB sha256|blake3 < PLAN\n"
	                "       volume dump IMAGE [PATH]\n");
	return 2;
}
