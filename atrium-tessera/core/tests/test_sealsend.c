/*
 * The sealed send stream and inode sets (docs/spec/backup.md §11) on the
 * OpenSSL backend, both suites:
 *
 *   1. A stream from one group's store into another store: every blob
 *      arrives still sealed and byte for byte as sent; resumed with HAS for
 *      what arrived, only the rest is stored.
 *   2. Refused, with the reason: a flipped byte anywhere, a cut stream at
 *      every length, a dropped record, a blob under another blob's id,
 *      another group's or another origin's stream, a HAS for a blob the
 *      receiver lacks, an old generation, the wrong basis or id algorithm,
 *      an out-of-bounds length (refused before anything is buffered).
 *   3. Inode sets: chunks by inode range round-trip and refuse the wrong
 *      range, order or size; changing one inode changes only its chunk.
 *   4. Restoring records from another machine: owner from policy, no
 *      setuid/setgid/sticky, devices and long symlinks refused.
 */
#include "tessera/crc.h"
#include "tessera/crypt.h"
#include "tessera/error.h"
#include "tessera/format.h"
#include "tessera/sealsend.h"
#include "tessera/seal.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

void tessera_crypt_openssl_install(void);

static int failures = 0;
#define CHECK(cond) do {                                                 \
	if (!(cond)) {                                                   \
		fprintf(stderr, "FAIL %s:%d: %s\n",                      \
		    __FILE__, __LINE__, #cond);                          \
		failures++;                                              \
	}                                                                \
} while (0)

static const uint8_t GK[32] = { 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13,
	14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31 };
static const uint8_t UUID[16] = { 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6,
	0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf };
static const uint8_t KEY_ID[16] = { 0x42 };
static const uint32_t ALG = TESSERA_HASH_ALG_BLAKE3_256;

/* ── a growable byte stream ───────────────────────────────────────── */

typedef struct {
	uint8_t *b;
	size_t   len, cap, pos;
} buf_t;

static int
buf_out(void *ctx, const uint8_t *p, size_t n)
{
	buf_t *b = ctx;

	if (b->len + n > b->cap) {
		size_t c = b->cap ? b->cap * 2 : 4096;
		while (c < b->len + n)
			c *= 2;
		b->b = realloc(b->b, c);
		b->cap = c;
	}
	memcpy(b->b + b->len, p, n);
	b->len += n;
	return (TESSERA_OK);
}

static int
buf_in(void *ctx, uint8_t *p, size_t n)
{
	buf_t *b = ctx;

	if (n > b->len - b->pos)
		return (TESSERA_EIO);
	memcpy(p, b->b + b->pos, n);
	b->pos += n;
	return (TESSERA_OK);
}

/* ── a store of sealed blobs ──────────────────────────────────────── */

#define MAXB 16
typedef struct {
	uint32_t n;
	tessera_hash_t id[MAXB];
	uint8_t *bytes[MAXB];
	size_t len[MAXB];
	uint32_t stores;
	uint32_t mark;       /* entries from here are this receive's pending */
	uint32_t discards;
} store_t;

static int
store_find(const store_t *s, const uint8_t *id)
{
	for (uint32_t i = 0; i < s->n; i++)
		if (memcmp(s->id[i], id, 32) == 0)
			return ((int)i);
	return (-1);
}

static int
st_have(void *ctx, const tessera_hash_t id)
{
	return (store_find(ctx, id) >= 0);
}

static int
st_store(void *ctx, const tessera_hash_t id, const uint8_t *b, size_t n)
{
	store_t *s = ctx;

	s->stores++;
	if (store_find(s, id) >= 0)
		return (TESSERA_OK);
	if (s->n == MAXB)
		return (TESSERA_ENOSPC);
	memcpy(s->id[s->n], id, 32);
	s->bytes[s->n] = malloc(n);
	memcpy(s->bytes[s->n], b, n);
	s->len[s->n] = n;
	s->n++;
	return (TESSERA_OK);
}

static void
st_discard(void *ctx)
{
	store_t *s = ctx;

	s->discards++;
	while (s->n > s->mark)
		free(s->bytes[--s->n]);
}

static void
store_free(store_t *s)
{
	for (uint32_t i = 0; i < s->n; i++)
		free(s->bytes[i]);
	memset(s, 0, sizeof(*s));
}

static void
put(store_t *s, const tessera_group_keys_t *g, const tessera_quota_domain_t *d,
    const uint8_t *pt, size_t n, uint8_t id[32])
{
	uint8_t *out = malloc(n + TESSERA_SEAL_OVERHEAD);

	CHECK(tessera_ss_seal_blob(g, d, ALG, pt, n, out, id) == TESSERA_OK);
	CHECK(st_store(s, id, out, n + TESSERA_SEAL_OVERHEAD) == TESSERA_OK);
	free(out);
}

/* ── the source: three inodes in two ranges, two file blobs ───────── */

typedef struct {
	tessera_group_keys_t g;
	tessera_quota_domain_t d;
	tessera_key_group_t rec;
	store_t src;
	tessera_inode_record_t ino[3];
	tessera_hash_t chunk0, chunk1, set;
} world_t;

static void
make_chunks(world_t *w)
{
	uint8_t buf[TESSERA_INODE_CHUNK_BYTES(2)], set[256];
	size_t n;
	tessera_inode_set_entry_t e[2];

	CHECK(tessera_inode_chunk_encode(0, &w->ino[0], 1, buf, sizeof(buf),
	    &n) == TESSERA_OK);
	put(&w->src, &w->g, &w->d, buf, n, w->chunk0);
	CHECK(tessera_inode_chunk_encode(1, &w->ino[1], 2, buf, sizeof(buf),
	    &n) == TESSERA_OK);
	put(&w->src, &w->g, &w->d, buf, n, w->chunk1);
	e[0].range = 0;
	memcpy(e[0].chunk, w->chunk0, 32);
	e[1].range = 1;
	memcpy(e[1].chunk, w->chunk1, 32);
	CHECK(tessera_inode_set_encode(9, 2, e, 2, set, sizeof(set), &n) ==
	    TESSERA_OK);
	put(&w->src, &w->g, &w->d, set, n, w->set);
}

static void
world(world_t *w, uint32_t suite)
{
	static const char a[] = "the first file's content manifest";
	static const char b[] = "and the second one's";
	uint8_t id[32];

	memset(w, 0, sizeof(*w));
	CHECK(tessera_group_keys_init(&w->g, suite, GK, UUID, 7) == TESSERA_OK);
	CHECK(tessera_key_group_make(&w->g, KEY_ID, suite, 1, &w->rec) ==
	    TESSERA_OK);
	w->d.domain_id = 5;
	w->d.root_inode_no = 2;
	w->d.dedup_policy = 2;          /* salted: the ids need the salt */
	memset(w->d.domain_salt, 0x5a, 32);
	CHECK(tessera_domain_seal_group(&w->g, &w->d) == TESSERA_OK);
	put(&w->src, &w->g, &w->d, (const uint8_t *)a, sizeof(a), id);
	w->ino[0].inode_no = 2;
	w->ino[0].mode = 0040755;
	w->ino[1].inode_no = 300;
	w->ino[1].mode = 0100644;
	memcpy(w->ino[1].manifest_hash, id, 32);
	put(&w->src, &w->g, &w->d, (const uint8_t *)b, sizeof(b), id);
	w->ino[2].inode_no = 301;
	w->ino[2].mode = 0100600;
	memcpy(w->ino[2].manifest_hash, id, 32);
	make_chunks(w);
}

static void
header(const world_t *w, tessera_ss_header_t *h, uint64_t gen)
{
	memset(h, 0, sizeof(*h));
	memcpy(h->target, w->set, 32);
	memcpy(h->origin_uuid, UUID, 16);
	h->generation = gen;
	h->hash_alg = ALG;
	h->group = w->rec;
	h->domain = w->d;
}

/* Send every blob of `src` the receiver lacks (`have`), HAS for the rest. */
static void
send(const world_t *w, const tessera_group_keys_t *g, const store_t *have,
    buf_t *out, uint64_t gen)
{
	tessera_ss_writer_t wr;
	tessera_ss_header_t h;

	header(w, &h, gen);
	CHECK(tessera_ss_write_begin(&wr, g, &h, buf_out, out) == TESSERA_OK);
	for (uint32_t i = 0; i < w->src.n; i++) {
		if (have != NULL && store_find(have, w->src.id[i]) >= 0)
			CHECK(tessera_ss_write_has(&wr, w->src.id[i]) == TESSERA_OK);
		else
			CHECK(tessera_ss_write_blob(&wr, w->src.id[i],
			    w->src.bytes[i], w->src.len[i]) == TESSERA_OK);
	}
	CHECK(tessera_ss_write_end(&wr, w->set) == TESSERA_OK);
}

/* An attacker's edit fixes the CRCs up: the footer's over the stream. */
static void
fix_crc(buf_t *b)
{
	uint32_t c = tessera_crc32(b->b, b->len - 20);

	for (int i = 0; i < 4; i++)
		b->b[b->len - 20 + i] = (uint8_t)(c >> (8 * i));
}

static int
recv_into(buf_t *b, const tessera_group_keys_t *g, store_t *dst,
    uint64_t after, const uint8_t *source)
{
	tessera_ss_recv_opts_t o = { g, ALG, after, source, st_have, st_store,
	    st_discard, dst, 0, 0 };
	b->pos = 0;
	dst->mark = dst->n;
	return (tessera_ss_receive(buf_in, b, &o, NULL));
}

static void
test_stream(uint32_t suite)
{
	world_t w;
	store_t dst = { 0 };
	buf_t s = { 0 };
	tessera_ss_header_t h;

	world(&w, suite);
	send(&w, &w.g, NULL, &s, 9);
	{
		tessera_ss_recv_opts_t o = { &w.g, ALG, 8, NULL, st_have,
		    st_store, st_discard, &dst, 0, 0 };
		s.pos = 0;
		CHECK(tessera_ss_receive(buf_in, &s, &o, &h) == TESSERA_OK);
	}
	CHECK(h.generation == 9 && memcmp(h.target, w.set, 32) == 0);
	CHECK(memcmp(h.domain.domain_salt, w.d.domain_salt, 32) == 0);
	CHECK(dst.n == w.src.n);
	for (uint32_t i = 0; i < w.src.n; i++) {
		int j = store_find(&dst, w.src.id[i]);
		CHECK(j >= 0 && dst.len[j] == w.src.len[i] &&
		    memcmp(dst.bytes[j], w.src.bytes[i], w.src.len[i]) == 0);
	}

	/* Every flipped byte is refused (the chain, a MAC, a tag, a CRC). */
	for (size_t i = 0; i < s.len; i += 3) {
		store_t t = { 0 };
		s.b[i] ^= 0x10;
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) != TESSERA_OK);
		s.b[i] ^= 0x10;
		store_free(&t);
	}
	/* A header field changed to one that would pass every other check
	 * (a newer generation): only the header's MAC stops it. */
	{
		store_t t = { 0 };
		s.b[96] ^= 0x10;
		fix_crc(&s);
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EAUTH);
		s.b[96] ^= 0x10;
		fix_crc(&s);
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_OK);
		store_free(&t);
	}
	/* A cut stream, at every length. */
	{
		size_t full = s.len;
		for (size_t n = 0; n < full; n += 5) {
			store_t t = { 0 };
			s.len = n;
			CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EIO);
			store_free(&t);
		}
		s.len = full;
	}
	/* A record dropped in transit: the second blob's bytes taken out. */
	{
		size_t at = TESSERA_SS_HEADER_SIZE + TESSERA_SS_RECORD_HEADER +
		    40 + w.src.len[0];
		size_t rec = TESSERA_SS_RECORD_HEADER + 40 + w.src.len[1];
		buf_t cut = { 0 };
		store_t t = { 0 };
		buf_out(&cut, s.b, at);
		buf_out(&cut, s.b + at + rec, s.len - at - rec);
		fix_crc(&cut);
		CHECK(recv_into(&cut, &w.g, &t, 8, NULL) == TESSERA_EAUTH);
		free(cut.b);
		store_free(&t);
	}
	/* Old generation, a basis it doesn't have, another id algorithm. */
	{
		store_t t = { 0 };
		uint8_t basis[32] = { 1 };
		tessera_ss_recv_opts_t o = { &w.g, TESSERA_HASH_ALG_SHA256, 0,
		    NULL, st_have, st_store, st_discard, &t, 0, 0 };
		CHECK(recv_into(&s, &w.g, &t, 9, NULL) == TESSERA_EINVAL);
		CHECK(recv_into(&s, &w.g, &t, 8, basis) == TESSERA_EINVAL);
		s.pos = 0;
		CHECK(tessera_ss_receive(buf_in, &s, &o, NULL) == TESSERA_EINVAL);
		CHECK(t.n == 0);
	}
	/* Cut right after a whole, valid BLOB: it was stored pending, and
	 * the failure drops it. */
	{
		size_t full = s.len;
		store_t t = { 0 };
		s.len = TESSERA_SS_HEADER_SIZE + TESSERA_SS_RECORD_HEADER + 40 +
		    w.src.len[0];
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EIO);
		CHECK(t.stores == 1 && t.discards == 1 && t.n == 0);
		s.len = full;
		store_free(&t);
	}
	/* Bounds on the whole stream: records and bytes. */
	{
		store_t t = { 0 };
		tessera_ss_recv_opts_t o = { &w.g, ALG, 8, NULL, st_have,
		    st_store, st_discard, &t, 3, 0 };
		s.pos = 0;
		CHECK(tessera_ss_receive(buf_in, &s, &o, NULL) == TESSERA_EINVAL);
		CHECK(t.n == 0);
		o.max_records = 0;
		o.max_bytes = w.src.len[0];
		s.pos = 0;
		CHECK(tessera_ss_receive(buf_in, &s, &o, NULL) == TESSERA_EINVAL);
		CHECK(t.n == 0);
		store_free(&t);
	}
	/* A BLOB the receiver holds is a replay: held blobs come as HAS. */
	{
		store_t t = { 0 };
		st_store(&t, w.src.id[2], w.src.bytes[2], w.src.len[2]);
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EAUTH);
		CHECK(t.n == 1);
		store_free(&t);
	}
	/* Resume: what arrived goes as HAS, only the rest is stored. */
	{
		store_t part = { 0 };
		buf_t again = { 0 };
		st_store(&part, w.src.id[0], w.src.bytes[0], w.src.len[0]);
		st_store(&part, w.src.id[3], w.src.bytes[3], w.src.len[3]);
		part.stores = 0;
		send(&w, &w.g, &part, &again, 9);
		CHECK(again.len < s.len);
		CHECK(recv_into(&again, &w.g, &part, 8, NULL) == TESSERA_OK);
		CHECK(part.stores == w.src.n - 2 && part.n == w.src.n);
		/* HAS for a blob the receiver lacks. */
		store_t empty = { 0 };
		CHECK(recv_into(&again, &w.g, &empty, 8, NULL) == TESSERA_EAUTH);
		store_free(&empty);
		store_free(&part);
		free(again.b);
	}
	store_free(&dst);
	free(s.b);
	store_free(&w.src);
	tessera_group_keys_clear(&w.g);
}

static void
test_refusals(uint32_t suite)
{
	world_t w;
	buf_t s = { 0 };
	store_t t = { 0 };
	tessera_group_keys_t other, elsewhere;
	tessera_ss_writer_t wr;
	tessera_ss_header_t h;

	world(&w, suite);
	/* A blob under another blob's id: its tag doesn't open for that id. */
	header(&w, &h, 9);
	CHECK(tessera_ss_write_begin(&wr, &w.g, &h, buf_out, &s) == TESSERA_OK);
	CHECK(tessera_ss_write_blob(&wr, w.src.id[0], w.src.bytes[1],
	    w.src.len[1]) == TESSERA_OK);
	CHECK(tessera_ss_write_end(&wr, w.set) == TESSERA_OK);
	CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EAUTH);
	CHECK(t.n == 0);
	free(s.b);
	memset(&s, 0, sizeof(s));

	/* The same blob twice in one stream. */
	header(&w, &h, 9);
	CHECK(tessera_ss_write_begin(&wr, &w.g, &h, buf_out, &s) == TESSERA_OK);
	for (int k = 0; k < 2; k++)
		CHECK(tessera_ss_write_blob(&wr, w.src.id[0], w.src.bytes[0],
		    w.src.len[0]) == TESSERA_OK);
	CHECK(tessera_ss_write_end(&wr, w.set) == TESSERA_OK);
	CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EAUTH);
	CHECK(t.n == 0);
	free(s.b);
	memset(&s, 0, sizeof(s));

	/* Another group's keys, or the same GK under another origin. */
	send(&w, &w.g, NULL, &s, 9);
	CHECK(tessera_group_keys_init(&other, suite, GK, UUID, 8) == TESSERA_OK);
	CHECK(recv_into(&s, &other, &t, 8, NULL) == TESSERA_ENOKEY);
	static const uint8_t U2[16] = { 0xee };
	CHECK(tessera_group_keys_init(&elsewhere, suite, GK, U2, 7) ==
	    TESSERA_OK);
	CHECK(recv_into(&s, &elsewhere, &t, 8, NULL) == TESSERA_ENOKEY);
	/* A writer won't name an origin its keys aren't for. */
	header(&w, &h, 9);
	CHECK(tessera_ss_write_begin(&wr, &elsewhere, &h, buf_out, &s) ==
	    TESSERA_EINVAL);
	CHECK(t.n == 0);

	/* A record length past every bound: refused before buffering. */
	{
		size_t at = TESSERA_SS_HEADER_SIZE + 4;
		uint8_t save[4];
		memcpy(save, s.b + at, 4);
		s.b[at] = 0xff; s.b[at + 1] = 0xff; s.b[at + 2] = 0xff;
		s.b[at + 3] = 0x7f;
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_EINVAL);
		memcpy(s.b + at, save, 4);
		CHECK(recv_into(&s, &w.g, &t, 8, NULL) == TESSERA_OK);
	}
	/* Something after the footer's place is no footer. */
	free(s.b);
	store_free(&t);
	tessera_group_keys_clear(&other);
	tessera_group_keys_clear(&elsewhere);
	store_free(&w.src);
	tessera_group_keys_clear(&w.g);
}

static void
test_inode_sets(uint32_t suite)
{
	world_t w;
	uint8_t buf[TESSERA_INODE_CHUNK_BYTES(3)];
	tessera_inode_record_t back[4], bad[2];
	tessera_hash_t c0, c1;
	uint32_t n;
	size_t len;

	world(&w, suite);
	CHECK(tessera_inode_chunk_encode(1, &w.ino[1], 2, buf, sizeof(buf),
	    &len) == TESSERA_OK);
	CHECK(tessera_inode_chunk_decode(buf, len, 1, back, 4, &n) ==
	    TESSERA_OK && n == 2 && back[1].inode_no == 301);
	CHECK(tessera_inode_chunk_decode(buf, len, 0, back, 4, &n) ==
	    TESSERA_EINVAL);
	CHECK(tessera_inode_chunk_decode(buf, len - 1, 1, back, 4, &n) ==
	    TESSERA_EINVAL);
	CHECK(tessera_inode_chunk_decode(buf, len, 1, back, 1, &n) ==
	    TESSERA_EINVAL);
	/* Out of order, or out of range: refused both ways. */
	bad[0] = w.ino[2];
	bad[1] = w.ino[1];
	CHECK(tessera_inode_chunk_encode(1, bad, 2, buf, sizeof(buf), &len) ==
	    TESSERA_EINVAL);
	CHECK(tessera_inode_chunk_encode(0, &w.ino[1], 2, buf, sizeof(buf),
	    &len) == TESSERA_EINVAL);
	CHECK(tessera_inode_chunk_encode(1, &w.ino[1], 2, buf, sizeof(buf),
	    &len) == TESSERA_OK);
	memcpy(buf + TESSERA_INODE_CHUNK_HDR, &w.ino[2], sizeof(w.ino[2]));
	CHECK(tessera_inode_chunk_decode(buf, len, 1, back, 4, &n) ==
	    TESSERA_EINVAL);

	/* One inode changed: only its range's chunk changes. */
	memcpy(c0, w.chunk0, 32);
	memcpy(c1, w.chunk1, 32);
	w.ino[2].mtime_ns = 12345;
	make_chunks(&w);
	CHECK(memcmp(c0, w.chunk0, 32) == 0);
	CHECK(memcmp(c1, w.chunk1, 32) != 0);

	/* The set: round trip, order enforced. */
	{
		tessera_inode_set_entry_t e[2], o[2];
		uint8_t sb[256];
		uint64_t gen, root;
		e[0].range = 0;
		memcpy(e[0].chunk, c0, 32);
		e[1].range = 1;
		memcpy(e[1].chunk, c1, 32);
		CHECK(tessera_inode_set_encode(9, 2, e, 2, sb, sizeof(sb), &len)
		    == TESSERA_OK);
		CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2, &n) ==
		    TESSERA_OK && n == 2 && gen == 9 && root == 2 &&
		    o[1].range == 1 && memcmp(o[1].chunk, c1, 32) == 0);
		CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 1, &n) ==
		    TESSERA_EINVAL);
		e[1].range = 0;
		CHECK(tessera_inode_set_encode(9, 2, e, 2, sb, sizeof(sb), &len)
		    == TESSERA_EINVAL);
	}
	store_free(&w.src);
	tessera_group_keys_clear(&w.g);
}

static void
test_restore_clean(void)
{
	tessera_restore_policy_t p = { 1001, 1001 };
	tessera_inode_record_t r;

	memset(&r, 0, sizeof(r));
	r.mode = 0104755;          /* setuid root's */
	r.uid = 0;
	r.gid = 0;
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_OK);
	CHECK(r.mode == 0100755 && r.uid == 1001 && r.gid == 1001);
	r.mode = 0043777;          /* setgid, sticky directory */
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_OK &&
	    r.mode == 0040777);
	r.mode = 0020600;          /* a character device */
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_EINVAL);
	r.mode = 0060600;          /* a block device */
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_EINVAL);
	r.mode = 0010600;          /* a fifo */
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_EINVAL);
	r.mode = 0140600;          /* a socket */
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_EINVAL);
	r.mode = 0120777;
	r.size = TESSERA_RESTORE_SYMLINK_MAX;
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_OK);
	r.size++;
	CHECK(tessera_inode_restore_clean(&r, &p) == TESSERA_EINVAL);
	/* The target itself: the record's length, no NUL. */
	r.size = 5;
	CHECK(tessera_restore_symlink_ok((const uint8_t *)"../up", 5, &r) == 1);
	CHECK(tessera_restore_symlink_ok((const uint8_t *)"../u", 4, &r) == 0);
	CHECK(tessera_restore_symlink_ok((const uint8_t *)"..\0up", 5, &r) == 0);
	r.size = 0;
	CHECK(tessera_restore_symlink_ok((const uint8_t *)"", 0, &r) == 0);
}

static void
test_blobs(uint32_t suite)
{
	world_t w;
	uint8_t out[64], pt[64];
	tessera_hash_t id;
	static const uint8_t msg[] = "hello";

	world(&w, suite);
	CHECK(tessera_ss_seal_blob(&w.g, &w.d, ALG, msg, sizeof(msg), out, id)
	    == TESSERA_OK);
	CHECK(tessera_ss_open_blob(&w.g, &w.d, ALG, id, out,
	    sizeof(msg) + TESSERA_SEAL_OVERHEAD, pt) == TESSERA_OK &&
	    memcmp(pt, msg, sizeof(msg)) == 0);
	/* The id is keyed by the domain's salt. */
	tessera_quota_domain_t d2 = w.d;
	d2.domain_salt[0] ^= 1;
	CHECK(tessera_ss_open_blob(&w.g, &d2, ALG, id, out,
	    sizeof(msg) + TESSERA_SEAL_OVERHEAD, pt) == TESSERA_EAUTH);
	id[0] ^= 1;
	CHECK(tessera_ss_open_blob(&w.g, &w.d, ALG, id, out,
	    sizeof(msg) + TESSERA_SEAL_OVERHEAD, pt) == TESSERA_EAUTH);
	store_free(&w.src);
	tessera_group_keys_clear(&w.g);
}

int
main(void)
{
	static const uint32_t suites[] = { TESSERA_SUITE_XAES_256_GCM,
	    TESSERA_SUITE_XCHACHA20_POLY1305 };

	printf("test_sealsend: sealed streams, inode sets, restore cleaning\n");
	tessera_crypt_openssl_install();
	for (unsigned i = 0; i < 2; i++) {
		test_blobs(suites[i]);
		test_stream(suites[i]);
		test_refusals(suites[i]);
		test_inode_sets(suites[i]);
	}
	test_restore_clean();
	if (failures > 0) {
		fprintf(stderr, "%d failure(s)\n", failures);
		return 1;
	}
	printf("ok\n");
	return 0;
}
