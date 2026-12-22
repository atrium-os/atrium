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
#include "tessera/manifest.h"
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
static const uint8_t ZERO_ID[32];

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

#define MAXB 320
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
	CHECK(tessera_inode_set_encode(9, 2, e, 2, NULL, 0, set, sizeof(set), &n) ==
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
	    st_discard, dst, 1000, 1u << 30 };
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
		    st_store, st_discard, &dst, 1000, 1u << 30 };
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
		    NULL, st_have, st_store, st_discard, &t, 1000, 1u << 30 };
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
		    st_store, st_discard, &t, 3, 1u << 30 };
		s.pos = 0;
		CHECK(tessera_ss_receive(buf_in, &s, &o, NULL) == TESSERA_EINVAL);
		CHECK(t.n == 0);
		o.max_records = 1000;
		o.max_bytes = w.src.len[0];
		s.pos = 0;
		CHECK(tessera_ss_receive(buf_in, &s, &o, NULL) == TESSERA_EINVAL);
		/* A forgotten bound is no bound: refused. */
		o.max_bytes = 0;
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
		CHECK(tessera_inode_set_encode(9, 2, e, 2, NULL, 0, sb, sizeof(sb), &len)
		    == TESSERA_OK);
		CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2, &n, NULL, NULL) ==
		    TESSERA_OK && n == 2 && gen == 9 && root == 2 &&
		    o[1].range == 1 && memcmp(o[1].chunk, c1, 32) == 0);
		CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 1, &n, NULL, NULL) ==
		    TESSERA_EINVAL);
		e[1].range = 0;
		CHECK(tessera_inode_set_encode(9, 2, e, 2, NULL, 0, sb, sizeof(sb), &len)
		    == TESSERA_EINVAL);
		/* Boundaries: kept, checked both ways. */
		e[1].range = 1;
		{
			uint64_t b[3] = { 7, 900, 0 }, ob[TESSERA_INODE_SET_MAX_BOUNDS];
			uint32_t nb = 0;
			CHECK(tessera_inode_set_encode(9, 2, e, 2, b, 2, sb,
			    sizeof(sb), &len) == TESSERA_OK &&
			    len == TESSERA_INODE_SET_BYTES(2, 2));
			CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2,
			    &n, ob, &nb) == TESSERA_OK && nb == 2 && ob[0] == 7 &&
			    ob[1] == 900);
			/* cut off, or one more word than it says */
			CHECK(tessera_inode_set_decode(sb, len - 8, &gen, &root, o,
			    2, &n, ob, &nb) == TESSERA_EINVAL);
			sb[28] = 3;
			CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2,
			    &n, NULL, NULL) == TESSERA_EINVAL);
			sb[28] = 2;
			sb[32] = 1;                  /* reserved */
			CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2,
			    &n, NULL, NULL) == TESSERA_EINVAL);
			sb[32] = 0;
			/* the root, zero, out of order: refused when written and
			 * when read */
			uint64_t bad[3][2] = { { 2, 9 }, { 0, 9 }, { 9, 9 } };
			for (int k = 0; k < 3; k++) {
				CHECK(tessera_inode_set_encode(9, 2, e, 2, bad[k], 2,
				    sb, sizeof(sb), &len) == TESSERA_EINVAL);
			}
			CHECK(tessera_inode_set_encode(9, 2, e, 2, b, 2, sb,
			    sizeof(sb), &len) == TESSERA_OK);
			sb[TESSERA_INODE_SET_BYTES(2, 0)] = 2;   /* 7 -> the root */
			CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2,
			    &n, NULL, NULL) == TESSERA_EINVAL);
			sb[TESSERA_INODE_SET_BYTES(2, 0)] = 7;
			CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2,
			    &n, NULL, NULL) == TESSERA_OK);
			sb[TESSERA_INODE_SET_BYTES(2, 1)] = 7;   /* 900 -> 7 */
			sb[TESSERA_INODE_SET_BYTES(2, 1) + 1] = 0;
			CHECK(tessera_inode_set_decode(sb, len, &gen, &root, o, 2,
			    &n, NULL, NULL) == TESSERA_EINVAL);
			CHECK(tessera_inode_set_encode(9, 2, e, 2, b,
			    TESSERA_INODE_SET_MAX_BOUNDS + 1, sb, sizeof(sb), &len)
			    == TESSERA_EINVAL);
		}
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


/* ── closures over real manifests ─────────────────────────────────── */

typedef struct {
	store_t *s;
	store_t seen;          /* ids visited, as a set */
	uint32_t visits, inodes;
	uint64_t last_ino[8];
	uint8_t  last_mft[8][32];
	int      need_present; /* a receiver's check: unknown ids fail */
} walkctx_t;

static int
wk_fetch(void *ctx, const tessera_hash_t id, const uint8_t **b, size_t *n)
{
	walkctx_t *c = ctx;
	int i = store_find(c->s, id);

	if (i < 0)
		return (TESSERA_ENOENT);
	*b = c->s->bytes[i];
	*n = c->s->len[i];
	return (TESSERA_OK);
}

static int
wk_visit(void *ctx, const tessera_hash_t id)
{
	walkctx_t *c = ctx;

	c->visits++;
	if (c->need_present && store_find(c->s, id) < 0)
		return (TESSERA_ENOENT);
	if (store_find(&c->seen, id) >= 0)
		return (1);
	st_store(&c->seen, id, (const uint8_t *)"", 1);
	return (0);
}

static int
wk_inode(void *ctx, const tessera_inode_record_t *r)
{
	walkctx_t *c = ctx;

	if (c->inodes < 8) {
		c->last_ino[c->inodes] = r->inode_no;
		memcpy(c->last_mft[c->inodes], r->manifest_hash, 32);
	}
	c->inodes++;
	return (TESSERA_OK);
}

/* Finalize a manifest as a group blob: its keyed id must be the one the
 * stream's re-id computes. */
static void
put_manifest(store_t *s, const tessera_group_keys_t *g,
    const tessera_quota_domain_t *d, tessera_manifest_builder_t *b,
    uint8_t id[32])
{
	uint8_t buf[4096], k[32], again[32];
	size_t n;

	CHECK(tessera_group_domain_id_key(g, d, k) == TESSERA_OK);
	CHECK(tessera_manifest_set_hash_alg(b, ALG) == TESSERA_OK);
	CHECK(tessera_manifest_set_id_key(b, k) == TESSERA_OK);
	CHECK(tessera_manifest_finalize(b, buf, sizeof(buf), &n, id) ==
	    TESSERA_OK);
	tessera_manifest_free(b);
	put(s, g, d, buf, n, again);
	CHECK(memcmp(again, id, 32) == 0);
}

typedef struct {
	world_t w;            /* group, domain, store (src) */
	tessera_hash_t set, data1, data2, xattrs;
	uint32_t blobs;
} tree_t;

/* Root directory 2 holding 300 (a chunked file with a hole, an xattr
 * store), 301 (a tree of chunk lists) and 302 (a symlink); `tag` changes
 * 300's content, so two trees share numbers but not files. */
static void
tree(tree_t *t, uint32_t suite, uint8_t tag)
{
	world_t *w = &t->w;
	tessera_manifest_builder_t *b;
	tessera_inode_record_t r[4];
	tessera_inode_set_entry_t e[2];
	uint8_t d1[64], d2[64], buf[TESSERA_INODE_CHUNK_BYTES(3)], sb[256];
	uint8_t root[32], f300[32], x300[32], leaf[32], f301[32], f302[32];
	size_t n;

	memset(t, 0, sizeof(*t));
	CHECK(tessera_group_keys_init(&w->g, suite, GK, UUID, 7) == TESSERA_OK);
	CHECK(tessera_key_group_make(&w->g, KEY_ID, suite, 1, &w->rec) ==
	    TESSERA_OK);
	w->d.domain_id = 5;
	w->d.root_inode_no = 2;
	CHECK(tessera_domain_seal_group(&w->g, &w->d) == TESSERA_OK);

	memset(d1, 'a' + tag, sizeof(d1));
	memset(d2, 'z', sizeof(d2));
	put(&w->src, &w->g, &w->d, d1, sizeof(d1), t->data1);
	put(&w->src, &w->g, &w->d, d2, sizeof(d2), t->data2);

	b = tessera_manifest_begin(TESSERA_MFT_CHUNK_LIST);
	tessera_manifest_add_chunk(b, t->data1, 0, 64, 0);
	tessera_manifest_add_chunk(b, ZERO_ID, 64, 64, TESSERA_CHUNK_FLAG_ZERO_HOLE);
	tessera_manifest_add_chunk(b, t->data2, 128, 64, 0);
	put_manifest(&w->src, &w->g, &w->d, b, f300);
	b = tessera_manifest_begin(TESSERA_MFT_XATTR_STORE);
	tessera_manifest_add_xattr(b, "user.tag", 8, (const uint8_t *)"x", 1);
	put_manifest(&w->src, &w->g, &w->d, b, x300);
	memcpy(t->xattrs, x300, 32);
	b = tessera_manifest_begin(TESSERA_MFT_CHUNK_LIST);
	tessera_manifest_add_chunk(b, t->data2, 0, 64, 0);
	put_manifest(&w->src, &w->g, &w->d, b, leaf);
	b = tessera_manifest_begin(TESSERA_MFT_CHUNK_TREE);
	tessera_manifest_add_tree_child(b, leaf, 0);
	tessera_manifest_set_logical_size(b, 64);
	put_manifest(&w->src, &w->g, &w->d, b, f301);
	b = tessera_manifest_begin(TESSERA_MFT_SYMLINK);
	tessera_manifest_set_symlink(b, "../up");
	put_manifest(&w->src, &w->g, &w->d, b, f302);
	b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY);
	tessera_manifest_add_dirent(b, 300, "a", 1);
	tessera_manifest_add_dirent(b, 301, "b", 1);
	tessera_manifest_add_dirent(b, 302, "c", 1);
	put_manifest(&w->src, &w->g, &w->d, b, root);

	memset(r, 0, sizeof(r));
	r[0].inode_no = 2;   r[0].mode = 0040755; memcpy(r[0].manifest_hash, root, 32);
	r[1].inode_no = 300; r[1].mode = 0100644; memcpy(r[1].manifest_hash, f300, 32);
	memcpy(r[1].xattr_hash, x300, 32);
	r[2].inode_no = 301; r[2].mode = 0100644; memcpy(r[2].manifest_hash, f301, 32);
	r[3].inode_no = 302; r[3].mode = 0120777; r[3].size = 5;
	memcpy(r[3].manifest_hash, f302, 32);
	CHECK(tessera_inode_chunk_encode(0, &r[0], 1, buf, sizeof(buf), &n) == TESSERA_OK);
	e[0].range = 0;
	put(&w->src, &w->g, &w->d, buf, n, e[0].chunk);
	CHECK(tessera_inode_chunk_encode(1, &r[1], 3, buf, sizeof(buf), &n) == TESSERA_OK);
	e[1].range = 1;
	put(&w->src, &w->g, &w->d, buf, n, e[1].chunk);
	CHECK(tessera_inode_set_encode(9, 2, e, 2, NULL, 0, sb, sizeof(sb), &n) == TESSERA_OK);
	put(&w->src, &w->g, &w->d, sb, n, t->set);
	t->blobs = w->src.n;
}

static tessera_ss_walk_note_t *walk_note;

static int
walk(tree_t *t, walkctx_t *c, uint32_t max)
{
	tessera_ss_walk_t wk = { &t->w.g, &t->w.d, ALG, wk_fetch, wk_visit,
	    wk_inode, c, max, walk_note };
	uint64_t gen = 0;
	int err;

	c->s = &t->w.src;
	if (max == 0)
		wk.max_nodes = 1000;
	err = tessera_ss_walk(&wk, t->set, &gen);
	if (err == TESSERA_OK)
		CHECK(gen == 9);
	return (err);
}

static void
test_walk(uint32_t suite)
{
	tree_t a, b;
	walkctx_t c;

	/* The closure is every blob of the version, each once. */
	tree(&a, suite, 0);
	memset(&c, 0, sizeof(c));
	CHECK(walk(&a, &c, 0) == TESSERA_OK);
	CHECK(c.seen.n == a.blobs);
	CHECK(c.inodes == 4 && c.last_ino[0] == 2 && c.last_ino[3] == 302);
	store_free(&c.seen);

	/* A receiver missing one data chunk: its closure check fails. */
	{
		int i = store_find(&a.w.src, a.data2);
		uint8_t *keep = a.w.src.bytes[i];
		memset(&c, 0, sizeof(c));
		c.need_present = 1;
		a.w.src.id[i][0] ^= 1;         /* hide it */
		CHECK(walk(&a, &c, 0) == TESSERA_ENOENT);
		a.w.src.id[i][0] ^= 1;
		a.w.src.bytes[i] = keep;
		store_free(&c.seen);
	}
	/* Missing an inode's own manifest (its xattrs), named by a record. */
	{
		int i = store_find(&a.w.src, a.xattrs);
		memset(&c, 0, sizeof(c));
		c.need_present = 1;
		a.w.src.id[i][0] ^= 1;
		CHECK(walk(&a, &c, 0) == TESSERA_ENOENT);
		a.w.src.id[i][0] ^= 1;
		store_free(&c.seen);
	}
	/* A forgotten bound is refused; a real one holds. */
	{
		tessera_ss_walk_t wk = { &a.w.g, &a.w.d, ALG, wk_fetch, wk_visit,
		    wk_inode, &c, 0 };
		memset(&c, 0, sizeof(c));
		c.s = &a.w.src;
		CHECK(tessera_ss_walk(&wk, a.set, NULL) == TESSERA_EINVAL);
	}
	/* A bound on the closure. */
	memset(&c, 0, sizeof(c));
	CHECK(walk(&a, &c, 4) == TESSERA_ETOOBIG);
	store_free(&c.seen);

	/* Two versions (or machines) with the same inode numbers: each is
	 * read through its own set, never the other's. */
	tree(&b, suite, 1);
	{
		walkctx_t ca, cb;
		memset(&ca, 0, sizeof(ca));
		memset(&cb, 0, sizeof(cb));
		CHECK(walk(&a, &ca, 0) == TESSERA_OK);
		CHECK(walk(&b, &cb, 0) == TESSERA_OK);
		CHECK(ca.last_ino[1] == 300 && cb.last_ino[1] == 300);
		CHECK(memcmp(ca.last_mft[1], cb.last_mft[1], 32) != 0);
		CHECK(memcmp(ca.last_mft[2], cb.last_mft[2], 32) == 0);
		store_free(&ca.seen);
		store_free(&cb.seen);
	}
	{
		tessera_inode_set_entry_t e[3] = { { 0, { 1 } }, { 1, { 2 } },
		    { 7, { 3 } } };
		CHECK(tessera_inode_set_find(e, 3, 2) == 0);
		CHECK(tessera_inode_set_find(e, 3, 300) == 1);
		CHECK(tessera_inode_set_find(e, 3, 7 * 256 + 5) == 2);
		CHECK(tessera_inode_set_find(e, 3, 600) == -1);
		CHECK(tessera_inode_set_find(e, 3, 9000) == -1);
		CHECK(tessera_inode_set_find(e, 0, 2) == -1);
	}
	store_free(&a.w.src);
	store_free(&b.w.src);
	tessera_group_keys_clear(&a.w.g);
	tessera_group_keys_clear(&b.w.g);
}

static void
test_walk_refusals(uint32_t suite)
{
	tree_t a;
	walkctx_t c;
	tessera_inode_set_entry_t e[2];
	uint8_t sb[256], bad[32];
	size_t n;

	/* A set naming chunk 1's blob for range 0: refused. */
	tree(&a, suite, 0);
	{
		tessera_inode_set_entry_t real[2];
		uint64_t gen, root;
		uint32_t k;
		int i = store_find(&a.w.src, a.set);
		uint8_t pt[256];
		CHECK(tessera_ss_open_blob(&a.w.g, &a.w.d, ALG, a.set,
		    a.w.src.bytes[i], a.w.src.len[i], pt) == TESSERA_OK);
		CHECK(tessera_inode_set_decode(pt, a.w.src.len[i] - 40, &gen,
		    &root, real, 2, &k, NULL, NULL) == TESSERA_OK);
		e[0].range = 0;
		memcpy(e[0].chunk, real[1].chunk, 32);
		CHECK(tessera_inode_set_encode(9, 2, e, 1, NULL, 0, sb, sizeof(sb), &n) ==
		    TESSERA_OK);
		put(&a.w.src, &a.w.g, &a.w.d, sb, n, a.set);
		memset(&c, 0, sizeof(c));
		CHECK(walk(&a, &c, 0) == TESSERA_EINVAL);
		store_free(&c.seen);
	}
	/* A fifo names the empty INLINE manifest (as the kmod makes it), and
	 * nothing with a body. */
	for (int body = 0; body < 2; body++) {
		tessera_manifest_builder_t *b =
		    tessera_manifest_begin(TESSERA_MFT_INLINE);
		tessera_inode_record_t r[2];
		uint8_t buf[TESSERA_INODE_CHUNK_BYTES(2)], em[32];
		CHECK(b != NULL);
		if (b == NULL)
			continue;
		CHECK(tessera_manifest_set_inline(b, (const uint8_t *)"x",
		    body ? 1 : 0) == TESSERA_OK);
		put_manifest(&a.w.src, &a.w.g, &a.w.d, b, em);
		memset(r, 0, sizeof(r));
		r[0].inode_no = 2;
		r[0].mode = 0040755;
		r[1].inode_no = 3;
		r[1].mode = 0010644;
		memcpy(r[1].manifest_hash, em, 32);
		CHECK(tessera_inode_chunk_encode(0, r, 2, buf, sizeof(buf),
		    &n) == TESSERA_OK);
		e[0].range = 0;
		put(&a.w.src, &a.w.g, &a.w.d, buf, n, e[0].chunk);
		CHECK(tessera_inode_set_encode(9, 2, e, 1, NULL, 0, sb, sizeof(sb),
		    &n) == TESSERA_OK);
		put(&a.w.src, &a.w.g, &a.w.d, sb, n, a.set);
		memset(&c, 0, sizeof(c));
		CHECK(walk(&a, &c, 0) == (body ? TESSERA_ECORRUPT : TESSERA_OK));
		store_free(&c.seen);
		/* A record with no POSIX type still names nothing. */
		if (!body) {
			r[1].mode = 0000644;
			CHECK(tessera_inode_chunk_encode(0, r, 2, buf,
			    sizeof(buf), &n) == TESSERA_OK);
			put(&a.w.src, &a.w.g, &a.w.d, buf, n, e[0].chunk);
			CHECK(tessera_inode_set_encode(9, 2, e, 1, NULL, 0, sb,
			    sizeof(sb), &n) == TESSERA_OK);
			put(&a.w.src, &a.w.g, &a.w.d, sb, n, a.set);
			memset(&c, 0, sizeof(c));
			CHECK(walk(&a, &c, 0) == TESSERA_ECORRUPT);
			store_free(&c.seen);
		}
	}
	/* A manifest kind no version holds. */
	{
		tessera_manifest_builder_t *b =
		    tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
		tessera_inode_record_t r;
		uint8_t buf[TESSERA_INODE_CHUNK_BYTES(1)], gc[32];
		CHECK(b != NULL);
		if (b != NULL) {
			put_manifest(&a.w.src, &a.w.g, &a.w.d, b, gc);
			memset(&r, 0, sizeof(r));
			r.inode_no = 2;
			r.mode = 0040755;
			memcpy(r.manifest_hash, gc, 32);
			CHECK(tessera_inode_chunk_encode(0, &r, 1, buf, sizeof(buf),
			    &n) == TESSERA_OK);
			e[0].range = 0;
			put(&a.w.src, &a.w.g, &a.w.d, buf, n, e[0].chunk);
			CHECK(tessera_inode_set_encode(9, 2, e, 1, NULL, 0, sb, sizeof(sb),
			    &n) == TESSERA_OK);
			put(&a.w.src, &a.w.g, &a.w.d, sb, n, a.set);
			tessera_ss_walk_note_t nt;
			memset(&c, 0, sizeof(c));
			memset(&nt, 0, sizeof(nt));
			walk_note = &nt;
			CHECK(walk(&a, &c, 0) == TESSERA_ECORRUPT);
			walk_note = NULL;
			/* The note names the manifest, its kind and the
			 * kinds a directory may name. */
			CHECK(nt.step != NULL && strcmp(nt.step, "manifest") == 0);
			CHECK(nt.kind == TESSERA_MFT_GC_ROOT_LIST);
			CHECK(memcmp(nt.id, gc, 32) == 0);
			CHECK(nt.may != 0 &&
			    (nt.may & (1u << TESSERA_MFT_GC_ROOT_LIST)) == 0);
			store_free(&c.seen);
		}
	}
	/* A blob whose bytes were swapped for another's under its id. */
	{
		tree_t t;
		tree(&t, suite, 0);
		int i = store_find(&t.w.src, t.set), j = (i == 0) ? 1 : 0;
		uint8_t *tmp = t.w.src.bytes[i];
		size_t tl = t.w.src.len[i];
		t.w.src.bytes[i] = t.w.src.bytes[j];
		t.w.src.len[i] = t.w.src.len[j];
		memset(&c, 0, sizeof(c));
		CHECK(walk(&t, &c, 0) == TESSERA_EAUTH);
		t.w.src.bytes[i] = tmp;
		t.w.src.len[i] = tl;
		store_free(&c.seen);
		store_free(&t.w.src);
		tessera_group_keys_clear(&t.w.g);
	}
	(void)bad;
	store_free(&a.w.src);
	tessera_group_keys_clear(&a.w.g);
}

/* ── a version's tree checked ─────────────────────────────────────── */

typedef struct {
	uint32_t ino, mode;
	uint32_t kids[4];       /* entries, 0-terminated */
	int      shape;         /* 0 flat, 1 2L, 2 B-tree leaf under an inner,
	                         * 3 as 2 with an inner key below its leaf's */
	const char *names[4];   /* NULL: n0, n1, ... */
	uint32_t same;          /* take this inode's manifest (a kind test) */
} vspec_t;

/* mkversion gives inode vs_over_ino this manifest, when set. */
static uint32_t vs_over_ino;
static uint8_t  vs_over[32];

static const char *
vs_name(const vspec_t *sp, int k, char buf[8])
{
	if (sp->names[k] != NULL)
		return (sp->names[k]);
	snprintf(buf, 8, "n%d", k);
	return (buf);
}

/* The boundaries the next mkversion writes into its set. */
static const uint64_t *mk_bounds;
static uint32_t mk_nb;

/* Build a version from `spec` (ascending inodes) in world w. */
static void
mkversion(world_t *w, const vspec_t *spec, uint32_t n, uint64_t root,
    uint8_t set_id[32])
{
	tessera_inode_record_t r[16];
	tessera_inode_set_entry_t e[8];
	uint32_t ne = 0;
	uint8_t buf[TESSERA_INODE_CHUNK_BYTES(16)], sb[512];
	size_t len;

	memset(r, 0, sizeof(r));
	for (uint32_t i = 0; i < n; i++) {
		r[i].inode_no = spec[i].ino;
		r[i].mode = spec[i].mode;
		r[i].nlink = 99;           /* the record's own count is ignored */
		if ((spec[i].mode & 0170000) != 0040000 || spec[i].kids[0] == 0)
			continue;
		tessera_manifest_builder_t *b;
		uint8_t flat[32], top[32];
		char nb[8];
		if (spec[i].shape >= 2) {
			int ord[4], m = 0;
			for (int k = 0; k < 4 && spec[i].kids[k]; k++)
				ord[m++] = k;
			/* a leaf ascends by name hash */
			for (int a = 0; a < m; a++)
				for (int c = a + 1; c < m; c++) {
					char x[8], y[8];
					const char *nx = vs_name(&spec[i], ord[a], x);
					const char *ny = vs_name(&spec[i], ord[c], y);
					if (tessera_dir_name_hash(ny, strlen(ny)) <
					    tessera_dir_name_hash(nx, strlen(nx))) {
						int t = ord[a];
						ord[a] = ord[c];
						ord[c] = t;
					}
				}
			b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY_BTREE);
			tessera_manifest_dir_btree_set_leaf(b, 1);
			for (int a = 0; a < m; a++) {
				const char *nm = vs_name(&spec[i], ord[a], nb);
				tessera_manifest_dir_btree_add_leaf(b,
				    tessera_dir_name_hash(nm, strlen(nm)),
				    spec[i].kids[ord[a]], nm, strlen(nm));
			}
			put_manifest(&w->src, &w->g, &w->d, b, flat);
			b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY_BTREE);
			tessera_manifest_dir_btree_set_leaf(b, 0);
			tessera_manifest_dir_btree_add_inner(b,
			    spec[i].shape == 3 ? 0 : UINT64_MAX, flat);
			put_manifest(&w->src, &w->g, &w->d, b, top);
		} else {
			b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY);
			for (int k = 0; k < 4 && spec[i].kids[k]; k++) {
				const char *nm = vs_name(&spec[i], k, nb);
				CHECK(tessera_manifest_add_dirent(b, spec[i].kids[k], nm,
				    strlen(nm)) == TESSERA_OK);
			}
			put_manifest(&w->src, &w->g, &w->d, b, flat);
			memcpy(top, flat, 32);
			if (spec[i].shape == 1) {
				b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY_2L);
				tessera_manifest_add_dir_bucket(b, 0, flat);
				put_manifest(&w->src, &w->g, &w->d, b, top);
			}
		}
		memcpy(r[i].manifest_hash, top, 32);
	}
	for (uint32_t i = 0; i < n; i++)
		if (vs_over_ino != 0 && spec[i].ino == vs_over_ino)
			memcpy(r[i].manifest_hash, vs_over, 32);
	for (uint32_t i = 0; i < n; i++)
		for (uint32_t j = 0; spec[i].same && j < n; j++)
			if (spec[j].ino == spec[i].same)
				memcpy(r[i].manifest_hash, r[j].manifest_hash, 32);
	for (uint32_t i = 0; i < n;) {
		uint64_t range = r[i].inode_no >> 8;
		uint32_t j = i;
		while (j < n && (r[j].inode_no >> 8) == range)
			j++;
		CHECK(tessera_inode_chunk_encode(range, &r[i], j - i, buf,
		    sizeof(buf), &len) == TESSERA_OK);
		e[ne].range = range;
		put(&w->src, &w->g, &w->d, buf, len, e[ne].chunk);
		ne++;
		i = j;
	}
	CHECK(tessera_inode_set_encode(9, root, e, ne, mk_bounds, mk_nb, sb,
	    sizeof(sb), &len) == TESSERA_OK);
	put(&w->src, &w->g, &w->d, sb, len, set_id);
}

static int
vload(world_t *w, const uint8_t set[32], tessera_version_t *v)
{
	static walkctx_t c;
	tessera_ss_walk_t wk = { &w->g, &w->d, ALG, wk_fetch, wk_visit, NULL,
	    &c, 1000 };

	store_free(&c.seen);
	memset(&c, 0, sizeof(c));
	c.s = &w->src;
	return (tessera_version_load(&wk, set, v));
}

#define D 0040755
#define F 0100644

static void
test_version(uint32_t suite)
{
	static tree_t t;
	tessera_version_t v;
	uint8_t set[32];
	int i;
#define w (t.w)

	tree(&t, suite, 0);   /* group, domain; reuse its store */
	{
		/* 2 { 300 file, 400 dir { 401 }, 401 again }, 402 nobody names. */
		vspec_t sp[] = {
			{ 2, D, { 300, 400, 401 }, 0 },
			{ 300, F, { 0 }, 0 },
			{ 400, D, { 401 }, 1 },
			{ 401, F, { 0 }, 0 },
			{ 402, F, { 0 }, 0 },
		};
		mkversion(&w, sp, 5, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_OK);
		CHECK(v.n == 5 && v.recs[v.root].inode_no == 2);
		CHECK(v.nlink[0] == 3);              /* ., .., 400's .. */
		CHECK(v.nlink[1] == 1);
		CHECK(v.nlink[2] == 2);              /* its name, . */
		CHECK(v.nlink[3] == 2);              /* two names */
		CHECK(v.nlink[4] == 0 && v.unreached == 1);
		CHECK(tessera_version_renumber(&v, 2, 77, 1000) == 77);
		CHECK(tessera_version_renumber(&v, 300, 77, 1000) == 1000);
		CHECK(tessera_version_renumber(&v, 400, 77, 1000) == 1001);
		CHECK(tessera_version_renumber(&v, 401, 77, 1000) == 1002);
		CHECK(tessera_version_renumber(&v, 402, 77, 1000) == 0);
		CHECK(tessera_version_renumber(&v, 9999, 77, 1000) == 0);
		i = tessera_version_find(&v, 401);
		CHECK(i == 3);
		tessera_version_free(&v);
	}
	{
		/* A B-tree directory's entries count too. */
		vspec_t sp[] = {
			{ 2, D, { 300 }, 2 },
			{ 300, F, { 0 }, 0 },
		};
		mkversion(&w, sp, 2, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_OK);
		CHECK(v.nlink[1] == 1 && v.unreached == 0);
		tessera_version_free(&v);
	}
	{
		/* A dangling entry: ENOENT, never the volume's table. */
		vspec_t sp[] = { { 2, D, { 300, 555 }, 0 }, { 300, F, { 0 }, 0 } };
		mkversion(&w, sp, 2, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_ENOENT);
		/* PD-M1: 555 is another folder's root, moved in here: a
		 * boundary, left out; still dangling when it is not one. */
		static const uint64_t b555[] = { 555 }, b556[] = { 556 };
		mk_bounds = b555;
		mk_nb = 1;
		mkversion(&w, sp, 2, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_OK);
		CHECK(v.bounded == 1 && v.nbounds == 1 && v.nlink[0] == 2 &&
		    v.nlink[1] == 1);
		tessera_version_free(&v);
		mk_bounds = b556;
		mkversion(&w, sp, 2, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_ENOENT);
		/* A boundary that is also in the set. */
		static const uint64_t b300[] = { 300 };
		mk_bounds = b300;
		mkversion(&w, sp, 2, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_EINVAL);
		mk_bounds = NULL;
		mk_nb = 0;
	}
	{
		/* A directory with two parents. */
		vspec_t sp[] = { { 2, D, { 400, 401 }, 0 }, { 400, D, { 402 }, 0 },
		    { 401, D, { 402 }, 0 }, { 402, D, { 0 }, 0 } };
		mkversion(&w, sp, 4, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_EINVAL);
	}
	{
		/* A cycle off to the side, and an entry naming the root. */
		vspec_t sp[] = { { 2, D, { 300 }, 0 }, { 300, F, { 0 }, 0 },
		    { 500, D, { 501 }, 0 }, { 501, D, { 500 }, 0 } };
		mkversion(&w, sp, 4, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_ELOOP);
		vspec_t sq[] = { { 2, D, { 400 }, 0 }, { 400, D, { 2 }, 0 } };
		mkversion(&w, sq, 2, 2, set);
		CHECK(vload(&w, set, &v) == TESSERA_ELOOP);
	}
	{
		/* No root, or a root that is a file (W-L1). */
		vspec_t sp[] = { { 2, D, { 0 }, 0 }, { 300, F, { 0 }, 0 } };
		mkversion(&w, sp, 2, 3, set);
		CHECK(vload(&w, set, &v) == TESSERA_ENOENT);
		/* The walk alone refuses it too: a sender never sends one. */
		{
			walkctx_t c;
			tessera_ss_walk_t wk = { &w.g, &w.d, ALG, wk_fetch, wk_visit,
			    NULL, &c, 1000 };
			memset(&c, 0, sizeof(c));
			c.s = &w.src;
			CHECK(tessera_ss_walk(&wk, set, NULL) == TESSERA_ENOENT);
			store_free(&c.seen);
		}
		mkversion(&w, sp, 2, 300, set);
		CHECK(vload(&w, set, &v) == TESSERA_ENOTDIR);
	}
	store_free(&w.src);
	tessera_group_keys_clear(&w.g);
#undef w
}

/* ── a version restored ───────────────────────────────────────────── */

static walkctx_t rc_ctx;
static tessera_ss_walk_t rc_walk;

static int
rload(world_t *w, const uint8_t set[32], tessera_version_t *v)
{
	store_free(&rc_ctx.seen);
	memset(&rc_ctx, 0, sizeof(rc_ctx));
	rc_ctx.s = &w->src;
	rc_walk = (tessera_ss_walk_t){ &w->g, &w->d, ALG, wk_fetch, wk_visit,
	    NULL, &rc_ctx, 1000 };
	return (tessera_version_load(&rc_walk, set, v));
}

/* Open a rebuilt manifest from the store. */
static tessera_manifest_parser_t *
ropen(world_t *w, const uint8_t id[32], uint8_t *pt, size_t cap)
{
	int i = store_find(&w->src, id);

	CHECK(i >= 0);
	if (i < 0 || w->src.len[i] - TESSERA_SEAL_OVERHEAD > cap)
		return (NULL);
	CHECK(tessera_ss_open_blob(&w->g, &w->d, ALG, id, w->src.bytes[i],
	    w->src.len[i], pt) == TESSERA_OK);
	return (tessera_manifest_parse(pt, w->src.len[i] - TESSERA_SEAL_OVERHEAD));
}

static void
test_restore(uint32_t suite)
{
	static tree_t t;
	static const tessera_restore_policy_t pol = { 1001, 1001 };
	tessera_version_t v;
	tessera_version_restore_t r;
	tessera_inode_record_t out;
	uint8_t set[32], pt[4096];
	tessera_manifest_parser_t *p;
	uint64_t ino;
	const char *nm;
	uint16_t nl;
#define w (t.w)

	tree(&t, suite, 0);
	{
		/* 2 { 300, 400 (2L) { 401, 402 fifo }, 500 (B-tree) { 401 } } */
		vspec_t sp[] = {
			{ 2, D, { 300, 400, 500 }, 0, { 0 }, 0 },
			{ 300, F, { 0 }, 0, { 0 }, 0 },
			{ 400, D, { 401, 402 }, 1, { 0 }, 0 },
			{ 401, F, { 0 }, 0, { 0 }, 0 },
			{ 402, 0010644, { 0 }, 0, { 0 }, 0 },
			{ 500, D, { 401 }, 2, { 0 }, 0 },
		};
		mkversion(&w, sp, 6, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_OK);
		CHECK(v.skipped == 1 && v.unreached == 0);
		CHECK(tessera_version_count(&v) == 4);
		r = (tessera_version_restore_t){ &rc_walk, &v, &pol, 77, 1000,
		    1u << 24, st_store, &w.src };
		CHECK(tessera_version_restore_check(&r) == TESSERA_OK);
		/* VR-L1 */
		r.first_free = 2;
		CHECK(tessera_version_restore_check(&r) == TESSERA_EINVAL);
		r.first_free = (1u << 24) - 3;
		CHECK(tessera_version_restore_check(&r) == TESSERA_OK);
		r.first_free = (1u << 24) - 2;
		CHECK(tessera_version_restore_check(&r) == TESSERA_ETOOBIG);
		r.first_free = UINT64_MAX - 1;
		CHECK(tessera_version_restore_check(&r) == TESSERA_ETOOBIG);
		r.first_free = 1000;
		r.root_to = 1003;
		CHECK(tessera_version_restore_check(&r) == TESSERA_EINVAL);
		r.root_to = 1004;
		CHECK(tessera_version_restore_check(&r) == TESSERA_OK);
		r.root_to = 77;
		r.ino_limit = (uint64_t)UINT32_MAX + 1;
		CHECK(tessera_version_restore_check(&r) == TESSERA_EINVAL);
		r.ino_limit = 1u << 24;
		r.root_parent = 50;
		r.quota_domain = 9;
		CHECK(tessera_version_restore_record(&r, 4, &out) ==
		    TESSERA_ENOENT);               /* the fifo */
		/* 300: a file, renumbered, cleaned; a file's parent field
		 * (the origin's number, if any) is not kept. */
		v.recs[1].parent_dir_inode = 123;
		CHECK(tessera_version_restore_record(&r, 1, &out) == TESSERA_OK);
		CHECK(out.inode_no == 1000 && out.nlink == 1 && out.uid == 1001);
		CHECK(out.parent_dir_inode == 0 && out.quota_domain == 9);
		CHECK(tessera_version_restore_record(&r, 3, &out) == TESSERA_OK);
		CHECK(out.inode_no == 1002 && out.nlink == 2);
		/* 400: 2L, its bucket holds 401 only, as 1002. */
		CHECK(tessera_version_restore_record(&r, 2, &out) == TESSERA_OK);
		CHECK(out.inode_no == 1001 && out.nlink == 2);
		CHECK(out.parent_dir_inode == 77 && out.quota_domain == 9);
		CHECK((p = ropen(&w, out.manifest_hash, pt, sizeof(pt))) != NULL);
		if (p != NULL) {
			tessera_dir_bucket_record_t bk;
			CHECK(tessera_manifest_parser_kind(p) ==
			    TESSERA_MFT_DIRECTORY_2L);
			CHECK(tessera_manifest_dir_bucket_at(p, 0, &bk) ==
			    TESSERA_OK);
			tessera_manifest_parser_free(p);
			uint8_t pt2[4096];
			p = ropen(&w, bk.bucket_manifest_hash, pt2, sizeof(pt2));
			CHECK(p != NULL && tessera_manifest_dirent_at(p, 0, &ino, &nm,
			    &nl) == TESSERA_OK && ino == 1002 && nl == 2 &&
			    memcmp(nm, "n0", 2) == 0);
			CHECK(p != NULL && tessera_manifest_dirent_at(p, 1, &ino, &nm,
			    &nl) == TESSERA_ENOENT);
			if (p != NULL)
				tessera_manifest_parser_free(p);
		}
		/* 500: inner -> leaf, key kept, 401 as 1002. */
		CHECK(tessera_version_restore_record(&r, 5, &out) == TESSERA_OK);
		CHECK(out.inode_no == 1003);
		CHECK((p = ropen(&w, out.manifest_hash, pt, sizeof(pt))) != NULL);
		if (p != NULL) {
			tessera_hash_t c;
			uint64_t key = 0;
			CHECK(tessera_manifest_dir_btree_is_leaf(p) == 0);
			CHECK(tessera_manifest_dir_btree_inner_at(p, 0, c) ==
			    TESSERA_OK);
			CHECK(tessera_manifest_dir_btree_inner_key_at(p, 0, &key) ==
			    TESSERA_OK && key == UINT64_MAX);
			tessera_manifest_parser_free(p);
			uint8_t pt2[4096];
			p = ropen(&w, c, pt2, sizeof(pt2));
			CHECK(p != NULL && tessera_manifest_dir_btree_leaf_at(p, 0,
			    &ino, &nm, &nl) == TESSERA_OK && ino == 1002);
			if (p != NULL)
				tessera_manifest_parser_free(p);
		}
		/* The root: 300, 400, 500 as 1000, 1001, 1003; it is root_to. */
		CHECK(tessera_version_restore_record(&r, 0, &out) == TESSERA_OK);
		CHECK(out.inode_no == 77 && out.nlink == 4);
		CHECK(out.parent_dir_inode == 50 && out.quota_domain == 9);
		CHECK((p = ropen(&w, out.manifest_hash, pt, sizeof(pt))) != NULL);
		if (p != NULL) {
			uint64_t want[3] = { 1000, 1001, 1003 };
			for (uint32_t k = 0; k < 3; k++)
				CHECK(tessera_manifest_dirent_at(p, k, &ino, &nm, &nl) ==
				    TESSERA_OK && ino == want[k]);
			tessera_manifest_parser_free(p);
		}
		/* A kept child the load left without a number is refused, never
		 * written as entry 0. */
		v.rank[1] = UINT32_MAX;
		CHECK(tessera_version_restore_record(&r, 0, &out) ==
		    TESSERA_EINVAL);
		tessera_version_free(&v);
	}
	{
		/* VR-L2: names a live directory can't hold. */
		const char *bad[] = { ".", "..", NULL };
		for (int b = 0; bad[b] != NULL; b++) {
			vspec_t sp[] = { { 2, D, { 300 }, 0, { bad[b] }, 0 },
			    { 300, F, { 0 }, 0, { 0 }, 0 } };
			mkversion(&w, sp, 2, 2, set);
			CHECK(rload(&w, set, &v) == TESSERA_EINVAL);
			vspec_t sq[] = { { 2, D, { 300 }, 2, { bad[b] }, 0 },
			    { 300, F, { 0 }, 0, { 0 }, 0 } };
			mkversion(&w, sq, 2, 2, set);
			CHECK(rload(&w, set, &v) == TESSERA_EINVAL);
		}
		/* A '/' only a B-tree leaf builder lets through. */
		vspec_t ss[] = { { 2, D, { 300 }, 2, { "a/b" }, 0 },
		    { 300, F, { 0 }, 0, { 0 }, 0 } };
		mkversion(&w, ss, 2, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_EINVAL);
		/* One name twice (two files) in a B-tree leaf (the flat builder
		 * refuses one): the load passes, the restore not. */
		vspec_t sb[] = { { 2, D, { 300, 301 }, 2, { "x", "x" }, 0 },
		    { 300, F, { 0 }, 0, { 0 }, 0 }, { 301, F, { 0 }, 0, { 0 }, 0 } };
		mkversion(&w, sb, 3, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_OK);
		r = (tessera_version_restore_t){ &rc_walk, &v, &pol, 77, 1000,
		    1u << 24, st_store, &w.src };
		CHECK(tessera_version_restore_record(&r, 0, &out) ==
		    TESSERA_EEXIST);
		tessera_version_free(&v);
	}
	{
		/* B-tree depth: a leaf under 7 inner nodes is 8 levels, the most
		 * a restore walks; one more is refused. */
		for (int levels = 7; levels <= 8; levels++) {
			tessera_manifest_builder_t *b;
			uint8_t id[32];
			b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY_BTREE);
			tessera_manifest_dir_btree_set_leaf(b, 1);
			tessera_manifest_dir_btree_add_leaf(b,
			    tessera_dir_name_hash("n0", 2), 300, "n0", 2);
			put_manifest(&w.src, &w.g, &w.d, b, id);
			for (int k = 0; k < levels; k++) {
				b = tessera_manifest_begin(TESSERA_MFT_DIRECTORY_BTREE);
				tessera_manifest_dir_btree_set_leaf(b, 0);
				tessera_manifest_dir_btree_add_inner(b, UINT64_MAX, id);
				put_manifest(&w.src, &w.g, &w.d, b, id);
			}
			vspec_t sp[] = { { 2, D, { 0 }, 0, { 0 }, 0 },
			    { 300, F, { 0 }, 0, { 0 }, 0 } };
			vs_over_ino = 2;
			memcpy(vs_over, id, 32);
			mkversion(&w, sp, 2, 2, set);
			vs_over_ino = 0;
			CHECK(rload(&w, set, &v) == TESSERA_OK);
			r = (tessera_version_restore_t){ &rc_walk, &v, &pol, 77, 1000,
			    1u << 24, st_store, &w.src };
			CHECK(tessera_version_restore_record(&r, 0, &out) ==
			    (levels == 7 ? TESSERA_OK : TESSERA_ELOOP));
			tessera_version_free(&v);
		}
	}
	{
		/* A B-tree key below its leaf's names: routed elsewhere. (Key
		 * order between siblings is checked too, but a key out of order
		 * always also puts some name outside its child's range, so that
		 * check is a second line and no planted fault in it is seen.) */
		vspec_t sp[] = { { 2, D, { 300 }, 3, { 0 }, 0 },
		    { 300, F, { 0 }, 0, { 0 }, 0 } };
		mkversion(&w, sp, 2, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_OK);
		r = (tessera_version_restore_t){ &rc_walk, &v, &pol, 77, 1000,
		    1u << 24, st_store, &w.src };
		CHECK(tessera_version_restore_record(&r, 0, &out) ==
		    TESSERA_ECORRUPT);
		tessera_version_free(&v);
	}
	{
		/* VR-L3: a file naming a directory's manifest, met after it or
		 * before it; a fifo with a manifest. */
		vspec_t sa[] = { { 2, D, { 400, 500 }, 0, { 0 }, 0 },
		    { 400, D, { 401 }, 0, { 0 }, 0 }, { 401, F, { 0 }, 0, { 0 }, 0 },
		    { 500, F, { 0 }, 0, { 0 }, 400 } };
		mkversion(&w, sa, 4, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_ECORRUPT);
		vspec_t sb[] = { { 2, D, { 300, 400 }, 0, { 0 }, 0 },
		    { 300, F, { 0 }, 0, { 0 }, 400 },
		    { 400, D, { 401 }, 0, { 0 }, 0 }, { 401, F, { 0 }, 0, { 0 }, 0 } };
		mkversion(&w, sb, 4, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_ECORRUPT);
		vspec_t sc[] = { { 2, D, { 300, 400 }, 0, { 0 }, 0 },
		    { 300, 0010644, { 0 }, 0, { 0 }, 400 },
		    { 400, D, { 401 }, 0, { 0 }, 0 }, { 401, F, { 0 }, 0, { 0 }, 0 } };
		mkversion(&w, sc, 4, 2, set);
		CHECK(rload(&w, set, &v) == TESSERA_ECORRUPT);
		/* Two directories sharing one manifest is no kind error: it is
		 * caught as two parents of what they hold. */
	}
	{
		/* PD-M1: a boundary's entry is not restored. */
		static const uint64_t b555[] = { 555 };
		vspec_t sp[] = { { 2, D, { 300, 555 }, 0, { 0 }, 0 },
		    { 300, F, { 0 }, 0, { 0 }, 0 } };
		mk_bounds = b555;
		mk_nb = 1;
		mkversion(&w, sp, 2, 2, set);
		mk_bounds = NULL;
		mk_nb = 0;
		CHECK(rload(&w, set, &v) == TESSERA_OK);
		CHECK(tessera_version_count(&v) == 1);
		r = (tessera_version_restore_t){ &rc_walk, &v, &pol, 77, 1000,
		    1u << 24, st_store, &w.src };
		CHECK(tessera_version_restore_record(&r, 0, &out) == TESSERA_OK);
		CHECK(out.inode_no == 77 && out.nlink == 2);
		CHECK((p = ropen(&w, out.manifest_hash, pt, sizeof(pt))) != NULL);
		if (p != NULL) {
			CHECK(tessera_manifest_dirent_at(p, 0, &ino, &nm, &nl) ==
			    TESSERA_OK && ino == 1000);
			CHECK(tessera_manifest_dirent_at(p, 1, &ino, &nm, &nl) ==
			    TESSERA_ENOENT);
			tessera_manifest_parser_free(p);
		}
		tessera_version_free(&v);
	}
	store_free(&rc_ctx.seen);
	store_free(&w.src);
	tessera_group_keys_clear(&w.g);
#undef w
}

/* A list from `b`, parsed; bytes kept in *buf for the parser's life. */
static tessera_manifest_parser_t *
groot_list(tessera_manifest_builder_t *b, uint8_t **buf)
{
	size_t len = 0;
	tessera_hash_t h;

	(void)tessera_manifest_finalize(b, NULL, 0, &len, h);
	*buf = malloc(len);
	if (*buf == NULL ||
	    tessera_manifest_finalize(b, *buf, len, &len, h) != TESSERA_OK)
		return (NULL);
	tessera_manifest_free(b);
	return (tessera_manifest_parse(*buf, len));
}

static void
groot_make_in(tessera_gc_root_t *r, char *name, uint64_t group,
    uint64_t domain, uint64_t gen, uint8_t mark)
{
	memset(r, 0, sizeof(*r));
	tessera_version_name(group, domain, gen, name);
	r->name = name;
	r->name_len = TESSERA_VERSION_NAME_LEN;
	r->flags = TESSERA_GC_ROOT_VERSION;
	r->created_at_ns = gen * 10;
	memset(r->pinned_hash, mark, 32);
}

/* A version of domain 3 of group. */
static void
groot_make(tessera_gc_root_t *r, char *name, uint64_t group, uint64_t gen,
    uint8_t mark)
{
	groot_make_in(r, name, group, 3, gen, mark);
}

static void
test_version_roots(void)
{
	char n1[TESSERA_VERSION_NAME_LEN], n2[TESSERA_VERSION_NAME_LEN],
	    n3[TESSERA_VERSION_NAME_LEN], n4[TESSERA_VERSION_NAME_LEN],
	    nx[TESSERA_VERSION_NAME_LEN];
	tessera_gc_root_t r1, r2, r3, r4, rx, plain;
	tessera_version_root_t v[4];
	uint32_t n = 99;
	uint8_t *b1 = NULL, *b2 = NULL, *b3 = NULL, *b4 = NULL;

	groot_make(&r1, n1, 5, 7, 0x11);
	groot_make(&r2, n2, 5, 9, 0x22);
	groot_make(&r3, n3, 6, 1, 0x33);
	groot_make(&r4, n4, 5, 8, 0x44);
	memset(&plain, 0, sizeof(plain));
	plain.name = "a-plain-root";
	plain.name_len = 12;
	memset(plain.pinned_hash, 0x55, 32);

	/* No list: no versions. */
	CHECK(tessera_version_roots(NULL, 5, 3, v, 4, &n) == TESSERA_OK && n == 0);

	/* Build up by edits, out of order: each lands in name order. */
	tessera_manifest_builder_t *b = tessera_manifest_begin(
	    TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(NULL, &r2, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p1 = groot_list(b, &b1);
	CHECK(p1 != NULL);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p1, &r3, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p2 = groot_list(b, &b2);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p2, &plain, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p3 = groot_list(b, &b3);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p3, &r1, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_free(b);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p3, &r4, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_builder_t *b5 = tessera_manifest_begin(
	    TESSERA_MFT_GC_ROOT_LIST);
	tessera_manifest_parser_t *p4 = groot_list(b, &b4);
	CHECK(p4 != NULL);
	/* p4: plain, (5,8), (5,9), (6,1) */
	tessera_gc_root_t e;
	CHECK(tessera_manifest_gc_root_at(p4, 0, &e) == TESSERA_OK &&
	    e.name_len == 12);
	CHECK(tessera_manifest_gc_root_at(p4, 1, &e) == TESSERA_OK &&
	    memcmp(e.name, n4, TESSERA_VERSION_NAME_LEN) == 0);
	CHECK(tessera_manifest_gc_root_at(p4, 3, &e) == TESSERA_OK &&
	    memcmp(e.name, n3, TESSERA_VERSION_NAME_LEN) == 0);
	CHECK(tessera_manifest_gc_root_at(p4, 4, &e) == TESSERA_ENOENT);

	/* Group 5's versions, newest first; a cap keeps the newest. */
	CHECK(tessera_version_roots(p4, 5, 3, v, 4, &n) == TESSERA_OK && n == 2 &&
	    v[0].generation == 9 && v[1].generation == 8 &&
	    v[0].set[0] == 0x22 && v[1].set[0] == 0x44 &&
	    v[0].created_at_ns == 90);
	memset(v, 0, sizeof(v));
	CHECK(tessera_version_roots(p4, 5, 3, v, 1, &n) == TESSERA_OK && n == 2 &&
	    v[0].generation == 9 && v[1].generation == 0);
	CHECK(tessera_version_roots(p4, 6, 3, v, 4, &n) == TESSERA_OK && n == 1 &&
	    v[0].generation == 1);
	CHECK(tessera_version_roots(p4, 7, 3, v, 4, &n) == TESSERA_OK && n == 0);
	CHECK(tessera_version_roots(p4, 0, 3, v, 4, &n) == TESSERA_EINVAL);
	CHECK(tessera_version_roots(p4, 5, 0, v, 4, &n) == TESSERA_EINVAL);
	CHECK(tessera_version_roots(p4, 5, 4, v, 4, &n) == TESSERA_OK && n == 0);

	/* A taken name; dropping one; dropping a missing one. */
	CHECK(tessera_gc_roots_edit(p4, &r2, NULL, 0, b5) == TESSERA_EEXIST);
	tessera_manifest_free(b5);
	b5 = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p4, NULL, n2, TESSERA_VERSION_NAME_LEN, b5) == TESSERA_OK);
	uint8_t *b6 = NULL;
	tessera_manifest_parser_t *p5 = groot_list(b5, &b6);
	CHECK(tessera_version_roots(p5, 5, 3, v, 4, &n) == TESSERA_OK && n == 1 &&
	    v[0].generation == 8);
	b5 = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p5, NULL, n2, TESSERA_VERSION_NAME_LEN, b5) == TESSERA_ENOENT);
	tessera_manifest_free(b5);

	/* A VERSION root whose name isn't a version name is refused. */
	memset(&rx, 0, sizeof(rx));
	memcpy(nx, "backup/0000000000000005/0000000000000003/zz00000000000001",
	    TESSERA_VERSION_NAME_LEN);
	rx.name = nx;
	rx.name_len = TESSERA_VERSION_NAME_LEN;
	rx.flags = TESSERA_GC_ROOT_VERSION;
	b5 = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p4, &rx, NULL, 0, b5) == TESSERA_OK);
	uint8_t *b7 = NULL;
	tessera_manifest_parser_t *p6 = groot_list(b5, &b7);
	CHECK(tessera_version_roots(p6, 5, 3, v, 4, &n) == TESSERA_ECORRUPT);
	/* ...and so is a list of another kind. */
	tessera_manifest_builder_t *bd = tessera_manifest_begin(
	    TESSERA_MFT_DIRECTORY);
	uint8_t *b8 = NULL;
	tessera_manifest_parser_t *pd = groot_list(bd, &b8);
	CHECK(pd != NULL && tessera_version_roots(pd, 5, 3, v, 4, &n) ==
	    TESSERA_ECORRUPT);
	b5 = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(pd, &r1, NULL, 0, b5) == TESSERA_ECORRUPT);
	tessera_manifest_free(b5);

	/* Dropping a group's versions keeps every other root. */
	uint32_t nd = 9;
	b5 = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_drop_group(p4, 5, b5, &nd) == TESSERA_OK &&
	    nd == 2);
	uint8_t *b9 = NULL;
	tessera_manifest_parser_t *p7 = groot_list(b5, &b9);
	CHECK(tessera_version_roots(p7, 5, 3, v, 4, &n) == TESSERA_OK && n == 0);
	CHECK(tessera_version_roots(p7, 6, 3, v, 4, &n) == TESSERA_OK && n == 1);
	CHECK(tessera_manifest_gc_root_at(p7, 0, &e) == TESSERA_OK &&
	    e.name_len == 12);
	CHECK(tessera_manifest_gc_root_at(p7, 2, &e) == TESSERA_ENOENT);
	b5 = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_drop_group(p6, 5, b5, &nd) == TESSERA_ECORRUPT);
	tessera_manifest_free(b5);
	tessera_manifest_parser_free(p7);
	free(b9);

	tessera_manifest_parser_free(p1);
	tessera_manifest_parser_free(p2);
	tessera_manifest_parser_free(p3);
	tessera_manifest_parser_free(p4);
	tessera_manifest_parser_free(p5);
	tessera_manifest_parser_free(p6);
	tessera_manifest_parser_free(pd);
	free(b1); free(b2); free(b3); free(b4); free(b6); free(b7); free(b8);
}

static void
test_version_names(void)
{
	char n[TESSERA_VERSION_NAME_LEN + 1];
	uint64_t g = 0, d = 0, gen = 0;

	tessera_version_name(0x1234, 0x77, 0xabcdef0012345678ull, n);
	n[TESSERA_VERSION_NAME_LEN] = 0;
	CHECK(strcmp(n, "backup/0000000000001234/0000000000000077/"
	    "abcdef0012345678") == 0);
	CHECK(tessera_version_name_parse(n, TESSERA_VERSION_NAME_LEN, &g, &d,
	    &gen) && g == 0x1234 && d == 0x77 && gen == 0xabcdef0012345678ull);
	/* names sort by group, then domain, then generation */
	char a[TESSERA_VERSION_NAME_LEN], b[TESSERA_VERSION_NAME_LEN];
	tessera_version_name(2, 5, 9, a);
	tessera_version_name(2, 5, 10, b);
	CHECK(memcmp(a, b, sizeof(a)) < 0);
	tessera_version_name(2, 6, 0, b);
	CHECK(memcmp(a, b, sizeof(a)) < 0);
	tessera_version_name(3, 1, 0, b);
	CHECK(memcmp(a, b, sizeof(a)) < 0);
	/* refusals: length, prefix, upper case, separators, group 0, domain 0 */
	CHECK(!tessera_version_name_parse(n, TESSERA_VERSION_NAME_LEN - 1, &g,
	    &d, &gen));
	n[0] = 'B';
	CHECK(!tessera_version_name_parse(n, TESSERA_VERSION_NAME_LEN, &g, &d,
	    &gen));
	n[0] = 'b';
	n[50] = 'A';
	CHECK(!tessera_version_name_parse(n, TESSERA_VERSION_NAME_LEN, &g, &d,
	    &gen));
	n[50] = '1';
	n[40] = '-';
	CHECK(!tessera_version_name_parse(n, TESSERA_VERSION_NAME_LEN, &g, &d,
	    &gen));
	n[40] = '/';
	CHECK(tessera_version_name_parse(n, TESSERA_VERSION_NAME_LEN, NULL,
	    NULL, NULL));
	tessera_version_name(0, 1, 1, a);
	CHECK(!tessera_version_name_parse(a, TESSERA_VERSION_NAME_LEN, &g, &d,
	    &gen));
	tessera_version_name(1, 0, 1, a);
	CHECK(!tessera_version_name_parse(a, TESSERA_VERSION_NAME_LEN, &g, &d,
	    &gen));
}

/* A group's domains each have their own versions (a persona's app data
 * and folders); dropping the group drops them all. */
static void
test_version_domains(void)
{
	char na[TESSERA_VERSION_NAME_LEN], nb[TESSERA_VERSION_NAME_LEN],
	    nc[TESSERA_VERSION_NAME_LEN], nd[TESSERA_VERSION_NAME_LEN];
	tessera_gc_root_t ra, rb, rc_, rd;
	tessera_version_root_t v[4];
	uint64_t doms[4];
	uint32_t n = 0, dropped = 0;
	uint8_t *b1 = NULL, *b2 = NULL, *b3 = NULL, *b4 = NULL, *b5 = NULL;

	/* Domains 7 and 9 of group 5 copied at the same generation 40, and
	 * domain 7 again at 41; group 6's domain 7 too. */
	groot_make_in(&ra, na, 5, 7, 40, 0xa1);
	groot_make_in(&rb, nb, 5, 9, 40, 0xb1);
	groot_make_in(&rc_, nc, 5, 7, 41, 0xa2);
	groot_make_in(&rd, nd, 6, 7, 40, 0xd1);
	tessera_manifest_builder_t *b = tessera_manifest_begin(
	    TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(NULL, &ra, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p1 = groot_list(b, &b1);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p1, &rb, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p2 = groot_list(b, &b2);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p2, &rc_, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p3 = groot_list(b, &b3);
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_edit(p3, &rd, NULL, 0, b) == TESSERA_OK);
	tessera_manifest_parser_t *p4 = groot_list(b, &b4);
	CHECK(p4 != NULL);

	/* The same generation in two domains is two versions. */
	CHECK(tessera_version_roots(p4, 5, 7, v, 4, &n) == TESSERA_OK &&
	    n == 2 && v[0].generation == 41 && v[1].generation == 40 &&
	    v[0].set[0] == 0xa2 && v[1].set[0] == 0xa1);
	CHECK(tessera_version_roots(p4, 5, 9, v, 4, &n) == TESSERA_OK &&
	    n == 1 && v[0].generation == 40 && v[0].set[0] == 0xb1);
	CHECK(tessera_version_roots(p4, 6, 7, v, 4, &n) == TESSERA_OK &&
	    n == 1 && v[0].set[0] == 0xd1);
	/* Group 5 has domains 7 and 9; a cap counts them all. */
	CHECK(tessera_version_domains(p4, 5, doms, 4, &n) == TESSERA_OK &&
	    n == 2 && doms[0] == 7 && doms[1] == 9);
	CHECK(tessera_version_domains(p4, 5, doms, 1, &n) == TESSERA_OK &&
	    n == 2 && doms[0] == 7);
	CHECK(tessera_version_domains(p4, 6, doms, 4, &n) == TESSERA_OK &&
	    n == 1 && doms[0] == 7);
	CHECK(tessera_version_domains(p4, 8, doms, 4, &n) == TESSERA_OK &&
	    n == 0);
	CHECK(tessera_version_domains(NULL, 5, doms, 4, &n) == TESSERA_OK &&
	    n == 0);
	CHECK(tessera_version_domains(p4, 0, doms, 4, &n) == TESSERA_EINVAL);
	/* Dropping group 5 takes both its domains' versions, not group 6's. */
	b = tessera_manifest_begin(TESSERA_MFT_GC_ROOT_LIST);
	CHECK(tessera_gc_roots_drop_group(p4, 5, b, &dropped) == TESSERA_OK &&
	    dropped == 3);
	tessera_manifest_parser_t *p5 = groot_list(b, &b5);
	CHECK(tessera_version_domains(p5, 5, doms, 4, &n) == TESSERA_OK &&
	    n == 0);
	CHECK(tessera_version_roots(p5, 6, 7, v, 4, &n) == TESSERA_OK &&
	    n == 1);
	tessera_manifest_parser_free(p1);
	tessera_manifest_parser_free(p2);
	tessera_manifest_parser_free(p3);
	tessera_manifest_parser_free(p4);
	tessera_manifest_parser_free(p5);
	free(b1); free(b2); free(b3); free(b4); free(b5);
}

int
main(void)
{
	static const uint32_t suites[] = { TESSERA_SUITE_XAES_256_GCM,
	    TESSERA_SUITE_XCHACHA20_POLY1305 };

	printf("test_sealsend: sealed streams, inode sets, restore cleaning\n");
	tessera_crypt_openssl_install();
	test_version_names();
	test_version_domains();
	test_version_roots();
	for (unsigned i = 0; i < 2; i++) {
		test_blobs(suites[i]);
		test_stream(suites[i]);
		test_refusals(suites[i]);
		test_inode_sets(suites[i]);
		test_walk(suites[i]);
		test_walk_refusals(suites[i]);
		test_version(suites[i]);
		test_restore(suites[i]);
	}
	test_restore_clean();
	if (failures > 0) {
		fprintf(stderr, "%d failure(s)\n", failures);
		return 1;
	}
	printf("ok\n");
	return 0;
}
