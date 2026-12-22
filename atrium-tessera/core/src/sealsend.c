/*
 * sealsend.c — the sealed send stream and inode sets (tessera/sealsend.h,
 * docs/spec/backup.md §11). Tests: tests/test_sealsend.c.
 *
 * Stream layout (little-endian):
 *
 *   header (384): "TESSDIFF" | version 2 | flags SEALED | target[32] |
 *                 source[32] | origin uuid[16] | generation u64 |
 *                 hash_alg u32 | 0 u32 | group record[128] |
 *                 domain record[128] | MAC[16] over the 368 bytes before it
 *   records:      kind u8 | 0[3] | payload_len u32 | crc32(payload) u32 | 0 u32
 *                 HAS: id[32]
 *                 BLOB: id[32] | plain_len u32 | sealed_len u32 | sealed
 *                 END_TARGET: target[32]
 *   footer (32):  "TDIFFEND" | record_count u32 | crc32 u32 | MAC[16]
 *
 * The footer MAC covers the header's MAC, the count and a chain hash over
 * every record header and id in order, so a dropped, repeated or reordered
 * record, or a cut stream, is refused even where each blob opens. The CRC
 * catches accidents; the MACs and tags are what is trusted.
 */
#include "tessera_compat.h"

#include "tessera/crc.h"
#include "tessera/crypt.h"
#include "tessera/error.h"
#include "tessera/hash.h"
#include "tessera/manifest.h"
#include "tessera/sealsend.h"

#define HEAD_BODY   (TESSERA_SS_HEADER_SIZE - 16u)
#define FIXED_HEAD  112u
#define BLOB_FIXED  40u      /* id + plain_len + sealed_len */

TESSERA_STATIC_ASSERT(sizeof(tessera_key_group_t) == 128, ss_group_size);
TESSERA_STATIC_ASSERT(sizeof(tessera_quota_domain_t) == 128, ss_domain_size);
/* Inode chunks carry the records as stored: their layout is the format. */
TESSERA_STATIC_ASSERT(sizeof(tessera_inode_record_t) == 144, ss_inode_size);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, inode_no) == 0, ss_ino_off);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, mode) == 8, ss_mode_off);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, uid) == 16, ss_uid_off);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, gid) == 20, ss_gid_off);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, size) == 56, ss_size_off);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, manifest_hash) == 72, ss_mft_off);
TESSERA_STATIC_ASSERT(offsetof(tessera_inode_record_t, quota_domain) == 136, ss_dom_off);
TESSERA_STATIC_ASSERT(FIXED_HEAD + 128 + 128 + 16 == TESSERA_SS_HEADER_SIZE,
    ss_header_size);

static const uint8_t ZERO32[32];

static inline void
put32(uint8_t *p, uint32_t v)
{
	for (int i = 0; i < 4; i++)
		p[i] = (uint8_t)(v >> (8 * i));
}

static inline void
put64(uint8_t *p, uint64_t v)
{
	for (int i = 0; i < 8; i++)
		p[i] = (uint8_t)(v >> (8 * i));
}

static inline uint32_t
get32(const uint8_t *p)
{
	return ((uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 |
	    (uint32_t)p[3] << 24);
}

static inline uint64_t
get64(const uint8_t *p)
{
	return ((uint64_t)get32(p) | (uint64_t)get32(p + 4) << 32);
}

/* chain = H(chain | record header | id) */
static void
chain_step(tessera_hash_t chain, const uint8_t rh[TESSERA_SS_RECORD_HEADER],
    const uint8_t id[32])
{
	uint8_t m[32 + TESSERA_SS_RECORD_HEADER + 32];

	memcpy(m, chain, 32);
	memcpy(m + 32, rh, TESSERA_SS_RECORD_HEADER);
	memcpy(m + 32 + TESSERA_SS_RECORD_HEADER, id, 32);
	tessera_blake3_256(m, sizeof(m), chain);
}

static int
footer_mac(const tessera_group_keys_t *g, const uint8_t head_mac[16],
    uint32_t count, const tessera_hash_t chain, uint8_t out[16])
{
	uint8_t m[16 + 4 + 32];

	memcpy(m, head_mac, 16);
	put32(m + 16, count);
	memcpy(m + 20, chain, 32);
	return (tessera_group_mac16(g, "tessera stream end", m, sizeof(m), out));
}

static void
header_encode(const tessera_ss_header_t *h, uint8_t out[HEAD_BODY])
{
	memset(out, 0, HEAD_BODY);
	memcpy(out, TESSERA_MAGIC_DIFF, 8);
	put32(out + 8, TESSERA_SS_VERSION);
	put32(out + 12, TESSERA_SS_FLAG_SEALED);
	memcpy(out + 16, h->target, 32);
	memcpy(out + 48, h->source, 32);
	memcpy(out + 80, h->origin_uuid, 16);
	put64(out + 96, h->generation);
	put32(out + 104, h->hash_alg);
	memcpy(out + FIXED_HEAD, &h->group, 128);
	memcpy(out + FIXED_HEAD + 128, &h->domain, 128);
}

/* ── writer ───────────────────────────────────────────────────────── */

static int
w_out(tessera_ss_writer_t *w, const uint8_t *b, size_t n)
{
	w->crc = tessera_crc32_update(w->crc, b, n);
	return (w->out(w->ctx, b, n));
}

int
tessera_ss_write_begin(tessera_ss_writer_t *w, const tessera_group_keys_t *g,
    const tessera_ss_header_t *h, tessera_ss_out_fn out, void *ctx)
{
	uint8_t head[TESSERA_SS_HEADER_SIZE];
	int err;

	if (w == NULL || g == NULL || h == NULL || out == NULL)
		return (TESSERA_EINVAL);
	if (h->group.group_id != g->group_id ||
	    h->domain.key_group != g->group_id ||
	    !tessera_ct_eq(h->origin_uuid, g->uuid, 16))
		return (TESSERA_EINVAL);
	memset(w, 0, sizeof(*w));
	w->g = g;
	w->out = out;
	w->ctx = ctx;
	w->crc = tessera_crc32_init();
	header_encode(h, head);
	err = tessera_group_mac16(g, "tessera stream head", head, HEAD_BODY,
	    head + HEAD_BODY);
	if (err != TESSERA_OK)
		return (err);
	memcpy(w->head_mac, head + HEAD_BODY, 16);
	memcpy(w->chain, w->head_mac, 16);
	return (w_out(w, head, sizeof(head)));
}

static int
w_record(tessera_ss_writer_t *w, uint8_t kind, const uint8_t id[32],
    const uint8_t *fixed_tail, size_t tail_len, const uint8_t *body,
    size_t body_len)
{
	uint8_t rh[TESSERA_SS_RECORD_HEADER];
	uint32_t crc;
	size_t plen = 32 + tail_len + body_len;
	int err;

	if (w->ended || w->count == UINT32_MAX || plen > UINT32_MAX)
		return (TESSERA_EINVAL);
	crc = tessera_crc32_init();
	crc = tessera_crc32_update(crc, id, 32);
	if (tail_len > 0)
		crc = tessera_crc32_update(crc, fixed_tail, tail_len);
	if (body_len > 0)
		crc = tessera_crc32_update(crc, body, body_len);
	memset(rh, 0, sizeof(rh));
	rh[0] = kind;
	put32(rh + 4, (uint32_t)plen);
	put32(rh + 8, tessera_crc32_final(crc));
	chain_step(w->chain, rh, id);
	w->count++;
	if ((err = w_out(w, rh, sizeof(rh))) != TESSERA_OK ||
	    (err = w_out(w, id, 32)) != TESSERA_OK)
		return (err);
	if (tail_len > 0 && (err = w_out(w, fixed_tail, tail_len)) != TESSERA_OK)
		return (err);
	if (body_len > 0)
		err = w_out(w, body, body_len);
	return (err);
}

int
tessera_ss_write_blob(tessera_ss_writer_t *w, const tessera_hash_t id,
    const uint8_t *sealed, size_t sealed_len)
{
	uint8_t tail[8];

	if (w == NULL || id == NULL || sealed == NULL ||
	    sealed_len < TESSERA_SEAL_OVERHEAD ||
	    sealed_len - TESSERA_SEAL_OVERHEAD > TESSERA_SS_MAX_PLAIN)
		return (TESSERA_EINVAL);
	put32(tail, (uint32_t)(sealed_len - TESSERA_SEAL_OVERHEAD));
	put32(tail + 4, (uint32_t)sealed_len);
	return (w_record(w, TESSERA_SS_BLOB, id, tail, sizeof(tail), sealed,
	    sealed_len));
}

int
tessera_ss_write_has(tessera_ss_writer_t *w, const tessera_hash_t id)
{
	if (w == NULL || id == NULL)
		return (TESSERA_EINVAL);
	return (w_record(w, TESSERA_SS_HAS, id, NULL, 0, NULL, 0));
}

int
tessera_ss_write_end(tessera_ss_writer_t *w, const tessera_hash_t target)
{
	uint8_t foot[TESSERA_SS_FOOTER_SIZE];
	int err;

	if (w == NULL || target == NULL)
		return (TESSERA_EINVAL);
	if ((err = w_record(w, TESSERA_SS_END_TARGET, target, NULL, 0, NULL,
	    0)) != TESSERA_OK)
		return (err);
	w->ended = 1;
	memcpy(foot, TESSERA_MAGIC_DIFF_END, 8);
	put32(foot + 8, w->count);
	if ((err = footer_mac(w->g, w->head_mac, w->count, w->chain,
	    foot + 16)) != TESSERA_OK)
		return (err);
	w->crc = tessera_crc32_update(w->crc, foot, 12);
	put32(foot + 12, tessera_crc32_final(w->crc));
	return (w->out(w->ctx, foot, sizeof(foot)));
}

/* ── blobs ────────────────────────────────────────────────────────── */

int
tessera_ss_seal_blob(const tessera_group_keys_t *g,
    const tessera_quota_domain_t *d, uint32_t hash_alg, const uint8_t *pt,
    size_t len, uint8_t *out, tessera_hash_t id)
{
	uint8_t k[32];
	int err;

	if (g == NULL || d == NULL || (pt == NULL && len > 0) || out == NULL ||
	    id == NULL || len > TESSERA_SS_MAX_PLAIN)
		return (TESSERA_EINVAL);
	if ((err = tessera_group_domain_id_key(g, d, k)) == TESSERA_OK &&
	    (err = tessera_keyed_id(hash_alg, k, pt, len, id)) == TESSERA_OK)
		err = tessera_blob_seal(&g->gblob, g->uuid, g->group_id, id, pt,
		    len, out);
	tessera_wipe(k, sizeof(k));
	return (err);
}

int
tessera_ss_open_blob(const tessera_group_keys_t *g,
    const tessera_quota_domain_t *d, uint32_t hash_alg,
    const tessera_hash_t id, const uint8_t *in, size_t len, uint8_t *pt)
{
	uint8_t k[32];
	tessera_hash_t again;
	size_t n;
	int err;

	if (g == NULL || d == NULL || id == NULL || in == NULL || pt == NULL ||
	    len < TESSERA_SEAL_OVERHEAD ||
	    len - TESSERA_SEAL_OVERHEAD > TESSERA_SS_MAX_PLAIN)
		return (TESSERA_EINVAL);
	n = len - TESSERA_SEAL_OVERHEAD;
	err = tessera_blob_open(&g->gblob, g->uuid, g->group_id, id, in, len,
	    pt);
	if (err == TESSERA_OK &&
	    (err = tessera_group_domain_id_key(g, d, k)) == TESSERA_OK &&
	    (err = tessera_keyed_id(hash_alg, k, pt, n, again)) == TESSERA_OK &&
	    !tessera_ct_eq(again, id, 32))
		err = TESSERA_EAUTH;
	tessera_wipe(k, sizeof(k));
	if (err != TESSERA_OK) {
		tessera_wipe(pt, n);
		if (err != TESSERA_EINVAL && err != TESSERA_ENOMEM)
			err = TESSERA_EAUTH;
	}
	return (err);
}

/* ── reader ───────────────────────────────────────────────────────── */

typedef struct {
	tessera_ss_in_fn in;
	void    *ctx;
	uint32_t crc;
} rd_t;

static int
rd(rd_t *r, uint8_t *b, size_t n)
{
	int err = r->in(r->ctx, b, n);

	if (err == TESSERA_OK)
		r->crc = tessera_crc32_update(r->crc, b, n);
	return (err);
}

static int
check_header(const uint8_t *head, const tessera_ss_recv_opts_t *o,
    tessera_ss_header_t *h)
{
	uint8_t mac[16];
	int err;

	if (memcmp(head, TESSERA_MAGIC_DIFF, 8) != 0 ||
	    get32(head + 8) != TESSERA_SS_VERSION ||
	    get32(head + 12) != TESSERA_SS_FLAG_SEALED ||
	    get32(head + 108) != 0)
		return (TESSERA_EINVAL);
	memcpy(h->target, head + 16, 32);
	memcpy(h->source, head + 48, 32);
	memcpy(h->origin_uuid, head + 80, 16);
	h->generation = get64(head + 96);
	h->hash_alg = get32(head + 104);
	memcpy(&h->group, head + FIXED_HEAD, 128);
	memcpy(&h->domain, head + FIXED_HEAD + 128, 128);
	/* Another group's, or for keys of another origin: not ours to open. */
	if (h->group.group_id != o->g->group_id ||
	    !tessera_ct_eq(h->origin_uuid, o->g->uuid, 16))
		return (TESSERA_ENOKEY);
	if ((err = tessera_group_mac16(o->g, "tessera stream head", head,
	    HEAD_BODY, mac)) != TESSERA_OK)
		return (err);
	if (!tessera_ct_eq(mac, head + HEAD_BODY, 16))
		return (TESSERA_EAUTH);
	if ((err = tessera_key_group_verify(o->g, &h->group)) != TESSERA_OK ||
	    (err = tessera_domain_verify_group(o->g, &h->domain)) != TESSERA_OK)
		return (err == TESSERA_ENOKEY ? TESSERA_ENOKEY : TESSERA_EAUTH);
	if (h->hash_alg != o->hash_alg || h->generation <= o->after_generation)
		return (TESSERA_EINVAL);
	if (tessera_ct_eq(h->target, ZERO32, 32))
		return (TESSERA_EINVAL);
	if (o->source == NULL ? !tessera_ct_eq(h->source, ZERO32, 32) :
	    !tessera_ct_eq(h->source, o->source, 32))
		return (TESSERA_EINVAL);
	return (TESSERA_OK);
}

int
tessera_ss_receive(tessera_ss_in_fn in, void *in_ctx,
    const tessera_ss_recv_opts_t *o, tessera_ss_header_t *hdr_out)
{
	uint8_t head[TESSERA_SS_HEADER_SIZE], rh[TESSERA_SS_RECORD_HEADER];
	uint8_t id[32], tail[8], foot[TESSERA_SS_FOOTER_SIZE], mac[16];
	uint8_t *sealed = NULL, *pt = NULL;
	size_t room = 0;
	tessera_ss_header_t h;
	tessera_hash_t chain;
	uint32_t count = 0;
	uint64_t bytes = 0;
	int stored = 0;
	rd_t r;
	int err, ended = 0;

	/* No bound is no default: a forgotten one is refused. */
	if (in == NULL || o == NULL || o->g == NULL || o->have == NULL ||
	    o->store == NULL || o->discard == NULL || o->max_records == 0 ||
	    o->max_bytes == 0)
		return (TESSERA_EINVAL);
	r.in = in;
	r.ctx = in_ctx;
	r.crc = tessera_crc32_init();
	if ((err = rd(&r, head, sizeof(head))) != TESSERA_OK)
		return (err);
	if ((err = check_header(head, o, &h)) != TESSERA_OK)
		return (err);
	if (hdr_out != NULL)
		*hdr_out = h;
	memset(chain, 0, sizeof(chain));
	memcpy(chain, head + HEAD_BODY, 16);

	while (!ended) {
		uint32_t plen, kind;

		if ((err = rd(&r, rh, sizeof(rh))) != TESSERA_OK)
			goto out;
		kind = rh[0];
		plen = get32(rh + 4);
		if (rh[1] | rh[2] | rh[3] | rh[12] | rh[13] | rh[14] | rh[15] ||
		    count >= o->max_records) {
			err = TESSERA_EINVAL;
			goto out;
		}
		/* Every length bounded before anything is read into memory. */
		switch (kind) {
		case TESSERA_SS_HAS:
		case TESSERA_SS_END_TARGET:
			if (plen != 32) {
				err = TESSERA_EINVAL;
				goto out;
			}
			break;
		case TESSERA_SS_BLOB:
			if (plen < BLOB_FIXED + TESSERA_SEAL_OVERHEAD ||
			    plen - BLOB_FIXED - TESSERA_SEAL_OVERHEAD >
			    TESSERA_SS_MAX_PLAIN) {
				err = TESSERA_EINVAL;
				goto out;
			}
			break;
		default:
			err = TESSERA_EINVAL;
			goto out;
		}
		if ((err = rd(&r, id, 32)) != TESSERA_OK)
			goto out;
		chain_step(chain, rh, id);
		count++;
		uint32_t crc = tessera_crc32_update(tessera_crc32_init(), id, 32);

		if (kind == TESSERA_SS_HAS) {
			if (tessera_crc32_final(crc) != get32(rh + 8)) {
				err = TESSERA_EINVAL;
				goto out;
			}
			if (o->have(o->ctx, id) != 1) {
				err = TESSERA_EAUTH;
				goto out;
			}
			continue;
		}
		if (kind == TESSERA_SS_END_TARGET) {
			if (tessera_crc32_final(crc) != get32(rh + 8) ||
			    !tessera_ct_eq(id, h.target, 32)) {
				err = TESSERA_EAUTH;
				goto out;
			}
			ended = 1;
			continue;
		}
		/* BLOB */
		if ((err = rd(&r, tail, sizeof(tail))) != TESSERA_OK)
			goto out;
		uint32_t plain = get32(tail), slen = get32(tail + 4);

		if (slen != plen - BLOB_FIXED ||
		    plain != slen - TESSERA_SEAL_OVERHEAD) {
			err = TESSERA_EINVAL;
			goto out;
		}
		bytes += slen;
		if (bytes > o->max_bytes) {
			err = TESSERA_EINVAL;
			goto out;
		}
		/* Held already (an earlier stream's, or this one's again): a
		 * held blob comes as HAS, so this is a replay. */
		if (o->have(o->ctx, id) != 0) {
			err = TESSERA_EAUTH;
			goto out;
		}
		/* Scratch grows to the largest blob seen, not the bound. */
		if (slen > room) {
			if (pt != NULL) {
				tessera_wipe(pt, room - TESSERA_SEAL_OVERHEAD);
				tessera_free(pt);
			}
			if (sealed != NULL)
				tessera_free(sealed);
			sealed = tessera_malloc(slen);
			pt = tessera_malloc(plain > 0 ? plain : 1);
			room = (sealed != NULL && pt != NULL) ? slen : 0;
			if (room == 0) {
				err = TESSERA_ENOMEM;
				goto out;
			}
		}
		if ((err = rd(&r, sealed, slen)) != TESSERA_OK)
			goto out;
		crc = tessera_crc32_update(crc, tail, sizeof(tail));
		crc = tessera_crc32_update(crc, sealed, slen);
		if (tessera_crc32_final(crc) != get32(rh + 8)) {
			err = TESSERA_EINVAL;
			goto out;
		}
		err = tessera_ss_open_blob(o->g, &h.domain, h.hash_alg, id,
		    sealed, slen, pt);
		tessera_wipe(pt, plain);
		if (err != TESSERA_OK)
			goto out;
		stored = 1;
		if ((err = o->store(o->ctx, id, sealed, slen)) != TESSERA_OK)
			goto out;
	}

	/* Footer: nothing may follow END_TARGET but it. */
	if ((err = r.in(r.ctx, foot, sizeof(foot))) != TESSERA_OK)
		goto out;
	r.crc = tessera_crc32_update(r.crc, foot, 12);
	if (memcmp(foot, TESSERA_MAGIC_DIFF_END, 8) != 0 ||
	    get32(foot + 8) != count ||
	    get32(foot + 12) != tessera_crc32_final(r.crc)) {
		err = TESSERA_EAUTH;
		goto out;
	}
	if ((err = footer_mac(o->g, head + HEAD_BODY, count, chain, mac)) !=
	    TESSERA_OK)
		goto out;
	if (!tessera_ct_eq(mac, foot + 16, 16))
		err = TESSERA_EAUTH;
out:
	if (err != TESSERA_OK && stored)
		o->discard(o->ctx);
	if (sealed != NULL)
		tessera_free(sealed);
	if (pt != NULL) {
		tessera_wipe(pt, room > TESSERA_SEAL_OVERHEAD ?
		    room - TESSERA_SEAL_OVERHEAD : 1);
		tessera_free(pt);
	}
	return (err);
}

/* ── inode sets ───────────────────────────────────────────────────── */

#define CHUNK_MAGIC  "TINC"
#define SET_MAGIC    "TISM"
#define FMT_VERSION  1u

int
tessera_inode_chunk_encode(uint64_t range,
    const tessera_inode_record_t *recs, uint32_t n, uint8_t *out,
    size_t cap, size_t *len)
{
	size_t need = TESSERA_INODE_CHUNK_BYTES(n);

	if (recs == NULL || out == NULL || len == NULL || n == 0 ||
	    n > TESSERA_INODE_CHUNK_MAX || cap < need)
		return (TESSERA_EINVAL);
	for (uint32_t i = 0; i < n; i++) {
		if ((uint64_t)recs[i].inode_no >> TESSERA_INODE_CHUNK_SHIFT !=
		    range || (i > 0 && recs[i].inode_no <= recs[i - 1].inode_no))
			return (TESSERA_EINVAL);
	}
	memset(out, 0, TESSERA_INODE_CHUNK_HDR);
	memcpy(out, CHUNK_MAGIC, 4);
	put32(out + 4, FMT_VERSION);
	put64(out + 8, range);
	put32(out + 16, n);
	memcpy(out + TESSERA_INODE_CHUNK_HDR, recs,
	    (size_t)n * sizeof(tessera_inode_record_t));
	*len = need;
	return (TESSERA_OK);
}

int
tessera_inode_chunk_decode(const uint8_t *in, size_t len, uint64_t range,
    tessera_inode_record_t *out, uint32_t cap, uint32_t *n)
{
	uint32_t count;

	if (in == NULL || out == NULL || n == NULL ||
	    len < TESSERA_INODE_CHUNK_HDR ||
	    memcmp(in, CHUNK_MAGIC, 4) != 0 || get32(in + 4) != FMT_VERSION ||
	    get64(in + 8) != range)
		return (TESSERA_EINVAL);
	for (size_t i = 20; i < TESSERA_INODE_CHUNK_HDR; i++)
		if (in[i] != 0)
			return (TESSERA_EINVAL);
	count = get32(in + 16);
	if (count == 0 || count > TESSERA_INODE_CHUNK_MAX || count > cap ||
	    len != TESSERA_INODE_CHUNK_BYTES(count))
		return (TESSERA_EINVAL);
	memcpy(out, in + TESSERA_INODE_CHUNK_HDR,
	    (size_t)count * sizeof(tessera_inode_record_t));
	for (uint32_t i = 0; i < count; i++) {
		if ((uint64_t)out[i].inode_no >> TESSERA_INODE_CHUNK_SHIFT !=
		    range || (i > 0 && out[i].inode_no <= out[i - 1].inode_no))
			return (TESSERA_EINVAL);
	}
	*n = count;
	return (TESSERA_OK);
}

/* Boundaries ascend, are nonzero and are never the root. */
static int
set_bounds_ok(const uint64_t *b, uint32_t nb, uint64_t root)
{
	for (uint32_t i = 0; i < nb; i++)
		if (b[i] == 0 || b[i] == root || (i > 0 && b[i] <= b[i - 1]))
			return (0);
	return (1);
}

int
tessera_inode_set_encode(uint64_t generation, uint64_t root_inode,
    const tessera_inode_set_entry_t *e, uint32_t n, const uint64_t *bounds,
    uint32_t nb, uint8_t *out, size_t cap, size_t *len)
{
	size_t need = TESSERA_INODE_SET_BYTES(n, nb);

	if ((e == NULL && n > 0) || (bounds == NULL && nb > 0) ||
	    out == NULL || len == NULL || n > TESSERA_INODE_SET_MAX ||
	    nb > TESSERA_INODE_SET_MAX_BOUNDS || cap < need ||
	    need > TESSERA_SS_MAX_PLAIN || !set_bounds_ok(bounds, nb, root_inode))
		return (TESSERA_EINVAL);
	for (uint32_t i = 1; i < n; i++)
		if (e[i].range <= e[i - 1].range)
			return (TESSERA_EINVAL);
	memset(out, 0, TESSERA_INODE_SET_HDR);
	memcpy(out, SET_MAGIC, 4);
	put32(out + 4, FMT_VERSION);
	put64(out + 8, generation);
	put64(out + 16, root_inode);
	put32(out + 24, n);
	put32(out + 28, nb);
	for (uint32_t i = 0; i < n; i++) {
		uint8_t *p = out + TESSERA_INODE_SET_HDR +
		    (size_t)i * TESSERA_INODE_SET_ENTRY;
		put64(p, e[i].range);
		memcpy(p + 8, e[i].chunk, 32);
	}
	for (uint32_t i = 0; i < nb; i++)
		put64(out + TESSERA_INODE_SET_BYTES(n, i), bounds[i]);
	*len = need;
	return (TESSERA_OK);
}

int
tessera_inode_set_decode(const uint8_t *in, size_t len, uint64_t *generation,
    uint64_t *root_inode, tessera_inode_set_entry_t *out, uint32_t cap,
    uint32_t *n, uint64_t *bounds, uint32_t *nb)
{
	uint32_t count, nbound;
	uint64_t prev = 0, root;

	if (in == NULL || generation == NULL || root_inode == NULL ||
	    n == NULL || len < TESSERA_INODE_SET_HDR ||
	    memcmp(in, SET_MAGIC, 4) != 0 || get32(in + 4) != FMT_VERSION)
		return (TESSERA_EINVAL);
	for (size_t i = 32; i < TESSERA_INODE_SET_HDR; i++)
		if (in[i] != 0)
			return (TESSERA_EINVAL);
	count = get32(in + 24);
	nbound = get32(in + 28);
	root = get64(in + 16);
	if (count > TESSERA_INODE_SET_MAX || count > cap ||
	    (count > 0 && out == NULL) ||
	    nbound > TESSERA_INODE_SET_MAX_BOUNDS ||
	    len != TESSERA_INODE_SET_BYTES(count, nbound))
		return (TESSERA_EINVAL);
	for (uint32_t i = 0; i < nbound; i++) {
		uint64_t b = get64(in + TESSERA_INODE_SET_BYTES(count, i));
		if (b == 0 || b == root || (i > 0 && b <= prev))
			return (TESSERA_EINVAL);
		if (bounds != NULL)
			bounds[i] = b;
		prev = b;
	}
	if (nb != NULL)
		*nb = nbound;
	for (uint32_t i = 0; i < count; i++) {
		const uint8_t *p = in + TESSERA_INODE_SET_HDR +
		    (size_t)i * TESSERA_INODE_SET_ENTRY;
		out[i].range = get64(p);
		memcpy(out[i].chunk, p + 8, 32);
		if (i > 0 && out[i].range <= out[i - 1].range)
			return (TESSERA_EINVAL);
	}
	*generation = get64(in + 8);
	*root_inode = get64(in + 16);
	*n = count;
	return (TESSERA_OK);
}

/* POSIX file types and bits, spelled out: the kernel build has no
 * <sys/stat.h> in this file's include set. */
#define M_FMT    0170000u
#define M_REG    0100000u
#define M_DIR    0040000u
#define M_LNK    0120000u
#define M_PERM   0000777u

int
tessera_inode_restore_clean(tessera_inode_record_t *r,
    const tessera_restore_policy_t *p)
{
	uint32_t type;

	if (r == NULL || p == NULL)
		return (TESSERA_EINVAL);
	type = r->mode & M_FMT;
	if (type != M_REG && type != M_DIR && type != M_LNK)
		return (TESSERA_EINVAL);       /* devices, fifos, sockets */
	if (type == M_LNK && r->size > TESSERA_RESTORE_SYMLINK_MAX)
		return (TESSERA_EINVAL);
	r->mode = type | (r->mode & M_PERM);   /* no setuid, setgid, sticky */
	r->uid = p->uid;
	r->gid = p->gid;
	return (TESSERA_OK);
}

int
tessera_restore_symlink_ok(const uint8_t *target, size_t len,
    const tessera_inode_record_t *r)
{
	if (target == NULL || r == NULL || len == 0 ||
	    len > TESSERA_RESTORE_SYMLINK_MAX || r->size != len)
		return (0);
	for (size_t i = 0; i < len; i++)
		if (target[i] == 0)
			return (0);
	return (1);
}

int
tessera_inode_set_find(const tessera_inode_set_entry_t *e, uint32_t n,
    uint64_t ino)
{
	uint64_t range = ino >> TESSERA_INODE_CHUNK_SHIFT;
	uint32_t lo = 0, hi = n;

	if (e == NULL)
		return (-1);
	while (lo < hi) {
		uint32_t mid = lo + (hi - lo) / 2;
		if (e[mid].range < range)
			lo = mid + 1;
		else
			hi = mid;
	}
	return (lo < n && e[lo].range == range ? (int)lo : -1);
}

/* ── closure walk ─────────────────────────────────────────────────── */

/* What a reference may name, as a set of manifest kinds (VR-L3): an
 * inode's type fixes the kinds of its manifest, and a manifest's kind the
 * kinds of what it names. 0 is a data chunk, never opened. */
#define K(k)       (1u << (k))
#define W_DATA     0u
#define W_FILE     (K(TESSERA_MFT_INLINE) | K(TESSERA_MFT_CHUNK_LIST) | \
                    K(TESSERA_MFT_CHUNK_TREE))
#define W_TREE     (K(TESSERA_MFT_CHUNK_LIST) | K(TESSERA_MFT_CHUNK_TREE))
#define W_DIR      (K(TESSERA_MFT_DIRECTORY) | K(TESSERA_MFT_DIRECTORY_2L) | \
                    K(TESSERA_MFT_DIRECTORY_BTREE))
#define W_BUCKET   K(TESSERA_MFT_DIRECTORY)
#define W_BTREE    K(TESSERA_MFT_DIRECTORY_BTREE)
#define W_LINK     K(TESSERA_MFT_SYMLINK)
#define W_XATTR    K(TESSERA_MFT_XATTR_STORE)
/* A device, fifo or socket: the kmod points it at the empty INLINE
 * manifest every empty file shares, or at nothing. W_EMPTY (no kind's
 * bit) says the INLINE body must be empty. */
#define W_EMPTY    (1u << 15)
#define W_SPECIAL  (K(TESSERA_MFT_INLINE) | W_EMPTY)

/* An INLINE manifest a W_EMPTY reference names must have no body. */
static int
wempty_ok(const tessera_manifest_parser_t *p, uint16_t may)
{
	const uint8_t *d;
	size_t dl = 0;

	if ((may & W_EMPTY) == 0)
		return (1);
	return (tessera_manifest_inline_data(p, &d, &dl) == TESSERA_OK &&
	    dl == 0);
}

typedef struct {
	tessera_hash_t id;
	uint16_t       kind;      /* the kinds it may be */
} wnode_t;

typedef struct {
	wnode_t  *v;
	uint32_t  n, cap, seen;
	uint32_t  rechecks;      /* seen manifests opened again for their kind */
	uint32_t  max;
} wstack_t;

static int wkind(const tessera_ss_walk_t *, const uint8_t *, uint16_t);

static void
wnote(const tessera_ss_walk_t *w, const char *step, const uint8_t *id,
    const tessera_inode_record_t *r, int kind, uint32_t may)
{
	tessera_ss_walk_note_t *n = w->note;

	if (n == NULL)
		return;
	n->step = step;
	if (id != NULL)
		memmove(n->id, id, 32);
	else
		memset(n->id, 0, 32);
	n->ino = r != NULL ? r->inode_no : 0;
	n->mode = r != NULL ? r->mode : 0;
	n->kind = kind;
	n->may = may;
}

static int
wpush(const tessera_ss_walk_t *w, wstack_t *st, const uint8_t *id,
    uint16_t kind)
{
	int r;

	if (tessera_ct_eq(id, ZERO32, 32))
		return (TESSERA_OK);           /* no manifest, a hole */
	if (st->seen >= st->max)
		return (TESSERA_ETOOBIG);
	if ((r = w->visit(w->ctx, id)) < 0)
		return (r);
	if (r == 1) {
		/* Met before under another reference: the kind this one may
		 * name is checked too (VR-L3), within the walk's bound. */
		if (kind == W_DATA)
			return (TESSERA_OK);
		if (st->rechecks >= st->max)
			return (TESSERA_ETOOBIG);
		st->rechecks++;
		return (wkind(w, id, kind));
	}
	if (r != 0)
		return (TESSERA_EINVAL);
	st->seen++;
	if (kind == W_DATA)
		return (TESSERA_OK);
	if (st->n == st->cap) {
		uint32_t c = st->cap ? st->cap * 2 : 64;
		wnode_t *nv;
		if (c < st->cap)
			return (TESSERA_ENOMEM);
		nv = tessera_malloc((size_t)c * sizeof(*nv));
		if (nv == NULL)
			return (TESSERA_ENOMEM);
		if (st->n > 0)
			memcpy(nv, st->v, (size_t)st->n * sizeof(*nv));
		if (st->v != NULL)
			tessera_free(st->v);
		st->v = nv;
		st->cap = c;
	}
	memcpy(st->v[st->n].id, id, 32);
	st->v[st->n].kind = kind;
	st->n++;
	return (TESSERA_OK);
}

/* Fetch and open one blob into a fresh buffer (*pt, *len). */
static int
wopen(const tessera_ss_walk_t *w, const uint8_t *id, uint8_t **pt,
    size_t *len)
{
	const uint8_t *sealed;
	size_t slen;
	int err;

	*pt = NULL;
	wnote(w, "fetch", id, NULL, -1, 0);
	if ((err = w->fetch(w->ctx, id, &sealed, &slen)) != TESSERA_OK)
		return (err);
	wnote(w, "open", id, NULL, -1, 0);
	if (sealed == NULL || slen < TESSERA_SEAL_OVERHEAD ||
	    slen - TESSERA_SEAL_OVERHEAD > TESSERA_SS_MAX_PLAIN)
		return (TESSERA_EINVAL);
	*len = slen - TESSERA_SEAL_OVERHEAD;
	if ((*pt = tessera_malloc(*len > 0 ? *len : 1)) == NULL)
		return (TESSERA_ENOMEM);
	err = tessera_ss_open_blob(w->g, w->d, w->hash_alg, id, sealed, slen,
	    *pt);
	if (err != TESSERA_OK) {
		tessera_free(*pt);
		*pt = NULL;
	}
	return (err);
}

static void
wclose(uint8_t *pt, size_t len)
{
	if (pt != NULL) {
		tessera_wipe(pt, len > 0 ? len : 1);
		tessera_free(pt);
	}
}

/* The ids a manifest names, pushed for the walk. */
static int
wmanifest(const tessera_ss_walk_t *w, wstack_t *st, const uint8_t *pt,
    size_t len, uint16_t may)
{
	tessera_manifest_parser_t *p = tessera_manifest_parse(pt, len);
	uint32_t n;
	int err = TESSERA_OK;

	if (p == NULL) {
		wnote(w, "manifest does not parse", w->note != NULL ?
		    w->note->id : NULL, NULL, -1, may);
		return (TESSERA_ECORRUPT);
	}
	wnote(w, "manifest", w->note != NULL ? w->note->id : NULL, NULL,
	    (int)tessera_manifest_parser_kind(p), may);
	if (tessera_manifest_parser_kind(p) >= 16 ||
	    (may & K(tessera_manifest_parser_kind(p))) == 0) {
		tessera_manifest_parser_free(p);
		return (TESSERA_ECORRUPT);     /* a kind this reference can't name */
	}
	if (!wempty_ok(p, may)) {
		tessera_manifest_parser_free(p);
		return (TESSERA_ECORRUPT);     /* a special with a body */
	}
	n = tessera_manifest_parser_count(p);
	switch (tessera_manifest_parser_kind(p)) {
	case TESSERA_MFT_INLINE:
	case TESSERA_MFT_SYMLINK:
	case TESSERA_MFT_XATTR_STORE:
	case TESSERA_MFT_DIRECTORY:     /* names inodes, not blobs */
		break;
	case TESSERA_MFT_CHUNK_LIST:
		for (uint32_t i = 0; i < n && err == TESSERA_OK; i++) {
			tessera_chunk_record_t c;
			if ((err = tessera_manifest_chunk_at(p, i, &c)) == TESSERA_OK &&
			    (c.flags & TESSERA_CHUNK_FLAG_ZERO_HOLE) == 0)
				err = wpush(w, st, c.chunk_hash, W_DATA);
		}
		break;
	case TESSERA_MFT_CHUNK_TREE:
		for (uint32_t i = 0; i < n && err == TESSERA_OK; i++) {
			tessera_tree_record_t t;
			if ((err = tessera_manifest_tree_at(p, i, &t)) == TESSERA_OK)
				err = wpush(w, st, t.child_manifest_hash, W_TREE);
		}
		break;
	case TESSERA_MFT_DIRECTORY_2L:
		for (uint32_t i = 0; i < n && err == TESSERA_OK; i++) {
			tessera_dir_bucket_record_t b;
			if ((err = tessera_manifest_dir_bucket_at(p, i, &b)) ==
			    TESSERA_OK)
				err = wpush(w, st, b.bucket_manifest_hash,
				    W_BUCKET);
		}
		break;
	case TESSERA_MFT_DIRECTORY_BTREE:
		if (tessera_manifest_dir_btree_is_leaf(p) == 0) {
			for (uint32_t i = 0; err == TESSERA_OK; i++) {
				tessera_hash_t c;
				int r = tessera_manifest_dir_btree_inner_at(p, i, c);
				if (r == TESSERA_ENOENT)
					break;
				err = r == TESSERA_OK ?
				    wpush(w, st, c, W_BTREE) : r;
			}
		}
		break;
	default:
		err = TESSERA_ECORRUPT;    /* no other kind belongs in a version */
	}
	tessera_manifest_parser_free(p);
	return (err);
}

/* The kind of an already-seen manifest, opened again: a blob the walk met
 * first under one reference (a directory's manifest) can be named by
 * another that may not name its kind (a file's), so each is checked. */
static int
wkind(const tessera_ss_walk_t *w, const uint8_t *id, uint16_t may)
{
	tessera_manifest_parser_t *p;
	uint8_t *pt;
	size_t len = 0;
	int err;

	if ((err = wopen(w, id, &pt, &len)) != TESSERA_OK)
		return (err);
	p = tessera_manifest_parse(pt, len);
	if (p == NULL)
		err = TESSERA_ECORRUPT;
	else if (tessera_manifest_parser_kind(p) >= 16 ||
	    (may & K(tessera_manifest_parser_kind(p))) == 0 ||
	    !wempty_ok(p, may))
		err = TESSERA_ECORRUPT;
	if (p != NULL)
		tessera_manifest_parser_free(p);
	wclose(pt, len);
	return (err);
}

/* An inode's two references, each to the kinds its type may name. A
 * device, fifo or socket names no manifest or the empty INLINE one. */
static int
wrecord(const tessera_ss_walk_t *w, wstack_t *st,
    const tessera_inode_record_t *r)
{
	uint16_t may;
	int err;

	switch (r->mode & 0170000u) {
	case 0100000u: may = W_FILE; break;
	case 0040000u: may = W_DIR;  break;
	case 0120000u: may = W_LINK; break;
	case 0020000u:                 /* character device */
	case 0060000u:                 /* block device */
	case 0010000u:                 /* fifo */
	case 0140000u: may = W_SPECIAL; break;  /* socket */
	default:       may = 0;      break;
	}
	wnote(w, "record", r->manifest_hash, r, -1, may);
	if (may == 0 && !tessera_ct_eq(r->manifest_hash, ZERO32, 32))
		return (TESSERA_ECORRUPT);
	if (may != 0) {
		if ((err = wpush(w, st, r->manifest_hash, may)) !=
		    TESSERA_OK)
			return (err);
	}
	return (wpush(w, st, r->xattr_hash, W_XATTR));
}

int
tessera_ss_walk(const tessera_ss_walk_t *w, const tessera_hash_t target,
    uint64_t *generation)
{
	wstack_t st = { 0 };
	tessera_inode_set_entry_t *e = NULL;
	tessera_inode_record_t *recs = NULL;
	uint8_t *pt = NULL;
	size_t len = 0;
	uint64_t gen, root;
	uint32_t n = 0;
	int err, r;

	if (w == NULL || w->g == NULL || w->d == NULL || w->fetch == NULL ||
	    w->visit == NULL || target == NULL || w->max_nodes == 0)
		return (TESSERA_EINVAL);
	st.max = w->max_nodes;
	/* The set itself. */
	if ((r = w->visit(w->ctx, target)) < 0)
		return (r);
	if ((err = wopen(w, target, &pt, &len)) != TESSERA_OK)
		goto out;
	if (len < TESSERA_INODE_SET_HDR) {
		err = TESSERA_EINVAL;
		goto out;
	}
	{
		uint32_t cap = (uint32_t)((len - TESSERA_INODE_SET_HDR) /
		    TESSERA_INODE_SET_ENTRY);
		e = tessera_malloc((size_t)(cap > 0 ? cap : 1) * sizeof(*e));
		if (e == NULL) {
			err = TESSERA_ENOMEM;
			goto out;
		}
		err = tessera_inode_set_decode(pt, len, &gen, &root, e, cap, &n,
		    NULL, NULL);
	}
	wclose(pt, len);
	pt = NULL;
	if (err != TESSERA_OK)
		goto out;
	if (generation != NULL)
		*generation = gen;
	recs = tessera_malloc(TESSERA_INODE_CHUNK_MAX * sizeof(*recs));
	if (recs == NULL) {
		err = TESSERA_ENOMEM;
		goto out;
	}
	int root_seen = 0;
	/* Each chunk: its records, then what each names. */
	for (uint32_t i = 0; i < n; i++) {
		uint32_t k;

		if (st.seen >= st.max) {
			err = TESSERA_ETOOBIG;
			goto out;
		}
		if ((r = w->visit(w->ctx, e[i].chunk)) < 0) {
			err = r;
			goto out;
		}
		st.seen++;
		if ((err = wopen(w, e[i].chunk, &pt, &len)) != TESSERA_OK)
			goto out;
		wnote(w, "inode chunk", e[i].chunk, NULL, -1, 0);
		err = tessera_inode_chunk_decode(pt, len, e[i].range, recs,
		    TESSERA_INODE_CHUNK_MAX, &k);
		wclose(pt, len);
		pt = NULL;
		if (err != TESSERA_OK)
			goto out;
		for (uint32_t j = 0; j < k; j++) {
			if (recs[j].inode_no == root) {
				if ((recs[j].mode & 0170000u) != 0040000u) {
					err = TESSERA_ENOTDIR;
					goto out;
				}
				root_seen = 1;
			}
			if (w->inode != NULL &&
			    (err = w->inode(w->ctx, &recs[j])) != TESSERA_OK)
				goto out;
			if ((err = wrecord(w, &st, &recs[j])) != TESSERA_OK)
				goto out;
		}
		/* Drain what this chunk named before the next. */
		wnote(w, "drain", NULL, NULL, -1, 0);
		while (st.n > 0) {
			wnode_t nd = st.v[--st.n];
			if ((err = wopen(w, nd.id, &pt, &len)) != TESSERA_OK)
				goto out;
			err = wmanifest(w, &st, pt, len, nd.kind);
			wclose(pt, len);
			pt = NULL;
			if (err != TESSERA_OK)
				goto out;
		}
	}
	/* W-L1: a version without its root directory is no tree. */
	err = root_seen ? TESSERA_OK : TESSERA_ENOENT;
out:
	wclose(pt, len);
	if (recs != NULL) {
		tessera_wipe(recs, TESSERA_INODE_CHUNK_MAX * sizeof(*recs));
		tessera_free(recs);
	}
	if (e != NULL)
		tessera_free(e);
	if (st.v != NULL)
		tessera_free(st.v);
	return (err);
}

/* ── a version's tree ─────────────────────────────────────────────── */

typedef struct {
	tessera_version_t *v;
	uint32_t           cap;
	uint32_t           max;
	int                order_bad;
	uint64_t           root_ino;
} vload_t;

static int
vl_inode(void *ctx, const tessera_inode_record_t *r)
{
	vload_t *l = ctx;
	tessera_version_t *v = l->v;

	if (v->n > 0 && r->inode_no <= v->recs[v->n - 1].inode_no) {
		l->order_bad = 1;
		return (TESSERA_EINVAL);
	}
	if (v->n == l->cap) {
		uint32_t c = l->cap ? l->cap * 2 : 256;
		tessera_inode_record_t *nr;
		if (c > l->max)
			c = l->max;
		if (v->n >= c)
			return (TESSERA_ETOOBIG);
		nr = tessera_malloc((size_t)c * sizeof(*nr));
		if (nr == NULL)
			return (TESSERA_ENOMEM);
		if (v->n > 0)
			memcpy(nr, v->recs, (size_t)v->n * sizeof(*nr));
		if (v->recs != NULL) {
			tessera_wipe(v->recs, (size_t)v->n * sizeof(*nr));
			tessera_free(v->recs);
		}
		v->recs = nr;
		l->cap = c;
	}
	v->recs[v->n++] = *r;
	return (TESSERA_OK);
}

typedef struct {
	const tessera_ss_walk_t *w;
	void *inner_ctx;
} vwrap_t;

/* The caller's visit, unchanged: the load needs its own inode callback. */
static int
vl_visit(void *ctx, const tessera_hash_t id)
{
	const vwrap_t *x = ((void **)ctx)[0];
	return (x->w->visit(x->inner_ctx, id));
}

static int
vl_fetch(void *ctx, const tessera_hash_t id, const uint8_t **b, size_t *n)
{
	const vwrap_t *x = ((void **)ctx)[0];
	return (x->w->fetch(x->inner_ctx, id, b, n));
}

static int
vl_inode_tr(void *ctx, const tessera_inode_record_t *r)
{
	return (vl_inode(((void **)ctx)[1], r));
}

int
tessera_version_find(const tessera_version_t *v, uint64_t ino)
{
	uint32_t lo = 0, hi;

	if (v == NULL)
		return (-1);
	hi = v->n;
	while (lo < hi) {
		uint32_t mid = lo + (hi - lo) / 2;
		if (v->recs[mid].inode_no < ino)
			lo = mid + 1;
		else
			hi = mid;
	}
	return (lo < v->n && v->recs[lo].inode_no == ino ? (int)lo : -1);
}

void
tessera_version_free(tessera_version_t *v)
{
	if (v == NULL)
		return;
	if (v->recs != NULL) {
		tessera_wipe(v->recs, (size_t)v->n * sizeof(*v->recs));
		tessera_free(v->recs);
	}
	if (v->nlink != NULL)
		tessera_free(v->nlink);
	if (v->parent != NULL)
		tessera_free(v->parent);
	if (v->rank != NULL)
		tessera_free(v->rank);
	if (v->bounds != NULL)
		tessera_free(v->bounds);
	memset(v, 0, sizeof(*v));
}

#define NO_PARENT  UINT32_MAX

/* The types a restore keeps (as tessera_inode_restore_clean): devices,
 * fifos and sockets are dropped with the entries that name them. */
static int
vkept(const tessera_inode_record_t *r)
{
	uint32_t t = r->mode & M_FMT;
	return (t == M_REG || t == M_DIR || t == M_LNK);
}

/* A name a live directory can hold (VR-L2): 1..TESSERA_PATH_NAME_MAX
 * bytes, no '/' or NUL, never "." or "..". */
static int
vname_ok(const char *n, uint16_t nl)
{
	if (n == NULL || nl == 0 || nl > TESSERA_PATH_NAME_MAX)
		return (0);
	if ((nl == 1 && n[0] == '.') || (nl == 2 && n[0] == '.' && n[1] == '.'))
		return (0);
	for (uint16_t i = 0; i < nl; i++)
		if (n[i] == '/' || n[i] == 0)
			return (0);
	return (1);
}

/* One directory entry: the child must be in the version; a directory gets
 * its one parent. */
/* Pass 1 (`count` 0): checks, and a directory gets its one parent. Pass 2
 * (`count` 1, reached directories only): links. */
/* Is ino one of the version's boundaries? */
static int
vbound(const tessera_version_t *v, uint64_t ino)
{
	uint32_t lo = 0, hi = v->nbounds;

	while (lo < hi) {
		uint32_t mid = lo + (hi - lo) / 2;
		if (v->bounds[mid] < ino)
			lo = mid + 1;
		else
			hi = mid;
	}
	return (lo < v->nbounds && v->bounds[lo] == ino);
}

static int
ventry(tessera_version_t *v, uint32_t dir, uint64_t child, int count)
{
	int c = tessera_version_find(v, child);

	if (c < 0 && vbound(v, child)) {
		if (!count)
			v->bounded++;          /* another folder's own version */
		return (TESSERA_OK);
	}
	if (c < 0)
		return (TESSERA_ENOENT);       /* dangling: never the volume's */
	if ((uint32_t)c == v->root)
		return (TESSERA_ELOOP);
	if (!count) {
		if ((v->recs[c].mode & M_FMT) == M_DIR) {
			if (v->parent[c] != NO_PARENT)
				return (TESSERA_EINVAL);  /* a second parent */
			v->parent[c] = dir;
		}
		return (TESSERA_OK);
	}
	if ((v->recs[c].mode & M_FMT) == M_DIR)
		v->nlink[dir]++;              /* the child's ".." */
	if (v->nlink[c] == UINT32_MAX)
		return (TESSERA_ETOOBIG);
	v->nlink[c]++;
	return (TESSERA_OK);
}

/* Every entry of directory `dir`, through whatever shape its manifest is. */
static int
vdir(const tessera_ss_walk_t *w, tessera_version_t *v, uint32_t dir, int count)
{
	wnode_t *stack = NULL;
	uint32_t sn = 0, scap = 0, steps = 0;
	uint8_t *pt = NULL;
	size_t len = 0;
	int err = TESSERA_OK;

	if (tessera_ct_eq(v->recs[dir].manifest_hash, ZERO32, 32))
		return (TESSERA_OK);           /* an empty directory */
	scap = 16;
	if ((stack = tessera_malloc(scap * sizeof(*stack))) == NULL)
		return (TESSERA_ENOMEM);
	memcpy(stack[0].id, v->recs[dir].manifest_hash, 32);
	sn = 1;
	while (sn > 0 && err == TESSERA_OK) {
		tessera_manifest_parser_t *p;
		tessera_hash_t id;

		if (++steps > w->max_nodes) {
			err = TESSERA_ETOOBIG;
			break;
		}
		memcpy(id, stack[--sn].id, 32);
		if ((err = wopen(w, id, &pt, &len)) != TESSERA_OK)
			break;
		p = tessera_manifest_parse(pt, len);
		if (p == NULL) {
			err = TESSERA_ECORRUPT;
			break;
		}
		uint32_t n = tessera_manifest_parser_count(p);
		switch (tessera_manifest_parser_kind(p)) {
		case TESSERA_MFT_DIRECTORY:
			for (uint32_t i = 0; err == TESSERA_OK; i++) {
				uint64_t ino;
				const char *name;
				uint16_t nl;
				int r = tessera_manifest_dirent_at(p, i, &ino, &name, &nl);
				if (r == TESSERA_ENOENT)
					break;
				if (r == TESSERA_OK && !vname_ok(name, nl))
					r = TESSERA_EINVAL;
				err = r == TESSERA_OK ? ventry(v, dir, ino, count) : r;
			}
			break;
		case TESSERA_MFT_DIRECTORY_2L:
		case TESSERA_MFT_DIRECTORY_BTREE: {
			int leaf = tessera_manifest_parser_kind(p) ==
			    TESSERA_MFT_DIRECTORY_BTREE ?
			    tessera_manifest_dir_btree_is_leaf(p) : 0;
			for (uint32_t i = 0; err == TESSERA_OK; i++) {
				tessera_hash_t child;
				int r;
				if (leaf) {
					uint64_t ino;
					const char *name;
					uint16_t nl;
					r = tessera_manifest_dir_btree_leaf_at(p, i, &ino,
					    &name, &nl);
					if (r == TESSERA_ENOENT)
						break;
					if (r == TESSERA_OK && !vname_ok(name, nl))
						r = TESSERA_EINVAL;
					err = r == TESSERA_OK ? ventry(v, dir, ino, count) : r;
					continue;
				}
				if (tessera_manifest_parser_kind(p) ==
				    TESSERA_MFT_DIRECTORY_2L) {
					tessera_dir_bucket_record_t b;
					if (i >= n)
						break;
					r = tessera_manifest_dir_bucket_at(p, i, &b);
					memcpy(child, b.bucket_manifest_hash, 32);
				} else {
					r = tessera_manifest_dir_btree_inner_at(p, i, child);
					if (r == TESSERA_ENOENT)
						break;
				}
				if (r != TESSERA_OK) {
					err = r;
					break;
				}
				if (sn == scap) {
					wnode_t *ns;
					if (scap >= w->max_nodes) {
						err = TESSERA_ETOOBIG;
						break;
					}
					ns = tessera_malloc((size_t)scap * 2 * sizeof(*ns));
					if (ns == NULL) {
						err = TESSERA_ENOMEM;
						break;
					}
					memcpy(ns, stack, (size_t)sn * sizeof(*ns));
					tessera_free(stack);
					stack = ns;
					scap *= 2;
				}
				memcpy(stack[sn++].id, child, 32);
			}
			break;
		}
		default:
			err = TESSERA_ENOTDIR;     /* a directory with a file's manifest */
		}
		tessera_manifest_parser_free(p);
		wclose(pt, len);
		pt = NULL;
	}
	wclose(pt, len);
	tessera_free(stack);
	return (err);
}

int
tessera_version_load(const tessera_ss_walk_t *w, const tessera_hash_t target,
    tessera_version_t *v)
{
	vload_t l;
	vwrap_t x;
	void *pair[2];
	tessera_ss_walk_t ww;
	uint64_t gen;
	int err, ri;

	if (w == NULL || v == NULL || target == NULL || w->max_nodes == 0)
		return (TESSERA_EINVAL);
	memset(v, 0, sizeof(*v));
	memset(&l, 0, sizeof(l));
	l.v = v;
	l.max = w->max_nodes;
	x.w = w;
	x.inner_ctx = w->ctx;
	pair[0] = &x;
	pair[1] = &l;
	ww = *w;
	ww.visit = vl_visit;
	ww.fetch = vl_fetch;
	ww.inode = vl_inode_tr;
	ww.ctx = pair;
	if ((err = tessera_ss_walk(&ww, target, &gen)) != TESSERA_OK)
		goto fail;
	/* The set's root: read it back out of the set blob's header. */
	{
		uint8_t *pt = NULL;
		size_t plen = 0;
		if ((err = wopen(w, target, &pt, &plen)) != TESSERA_OK)
			goto fail;
		uint64_t root = plen >= TESSERA_INODE_SET_HDR ? get64(pt + 16) : 0;
		uint32_t nb = plen >= TESSERA_INODE_SET_HDR ? get32(pt + 28) : 0;
		/* The walk decoded the set, so the count is in bounds. */
		if (nb > TESSERA_INODE_SET_MAX_BOUNDS) {
			wclose(pt, plen);
			err = TESSERA_EINVAL;
			goto fail;
		}
		v->bounds = tessera_malloc((size_t)(nb ? nb : 1) * 8u);
		if (v->bounds == NULL) {
			wclose(pt, plen);
			err = TESSERA_ENOMEM;
			goto fail;
		}
		{
			uint64_t g2, r2;
			uint32_t n2;
			uint32_t ecap = (uint32_t)((plen - TESSERA_INODE_SET_HDR) /
			    TESSERA_INODE_SET_ENTRY);
			tessera_inode_set_entry_t *e2 = tessera_malloc(
			    (size_t)(ecap ? ecap : 1) * sizeof(*e2));
			err = e2 == NULL ? TESSERA_ENOMEM :
			    tessera_inode_set_decode(pt, plen, &g2, &r2, e2, ecap,
			    &n2, v->bounds, &v->nbounds);
			if (e2 != NULL)
				tessera_free(e2);
		}
		wclose(pt, plen);
		if (err != TESSERA_OK)
			goto fail;
		for (uint32_t b = 0; b < v->nbounds; b++)
			if (tessera_version_find(v, v->bounds[b]) >= 0) {
				err = TESSERA_EINVAL;   /* a boundary in the set */
				goto fail;
			}
		ri = tessera_version_find(v, root);
		if (ri < 0) {
			err = TESSERA_ENOENT;
			goto fail;
		}
		v->root = (uint32_t)ri;
	}
	v->nlink = tessera_malloc((size_t)(v->n ? v->n : 1) * sizeof(uint32_t));
	v->parent = tessera_malloc((size_t)(v->n ? v->n : 1) * sizeof(uint32_t));
	v->rank = tessera_malloc((size_t)(v->n ? v->n : 1) * sizeof(uint32_t));
	if (v->nlink == NULL || v->parent == NULL || v->rank == NULL) {
		err = TESSERA_ENOMEM;
		goto fail;
	}
	for (uint32_t i = 0; i < v->n; i++) {
		v->nlink[i] = 0;
		v->parent[i] = NO_PARENT;
	}
	/* Pass 1: every entry checked, each directory's one parent. */
	for (uint32_t i = 0; i < v->n; i++)
		if ((v->recs[i].mode & M_FMT) == M_DIR &&
		    (err = vdir(w, v, i, 0)) != TESSERA_OK)
			goto fail;
	/* Which directories reach the root; a cycle never does, in n steps.
	 * rank[] marks reached directories for now. */
	for (uint32_t i = 0; i < v->n; i++) {
		uint32_t at = i, steps = 0;

		v->rank[i] = 0;
		if ((v->recs[i].mode & M_FMT) != M_DIR)
			continue;
		while (at != v->root && v->parent[at] != NO_PARENT) {
			at = v->parent[at];
			if (++steps > v->n) {
				err = TESSERA_ELOOP;
				goto fail;
			}
		}
		v->rank[i] = at == v->root;
	}
	/* Pass 2: links, from reached directories only. */
	for (uint32_t i = 0; i < v->n; i++) {
		if (!v->rank[i])
			continue;
		v->nlink[i] += 2;              /* "." and its name in its parent
		                                * (the root: its own "..") */
		if (i != v->root)
			v->nlink[i] -= 1;      /* its name is counted by the parent */
		if ((err = vdir(w, v, i, 1)) != TESSERA_OK)
			goto fail;
	}
	/* Numbers for a restore: reached non-root inodes in order. Unreached
	 * ones (an unlinked-but-open file, a cut-off subtree) are dropped. */
	{
		uint32_t next = 0;
		for (uint32_t i = 0; i < v->n; i++) {
			int reached = (v->recs[i].mode & M_FMT) == M_DIR ?
			    v->rank[i] != 0 : v->nlink[i] > 0;
			if (i == v->root)
				v->rank[i] = NO_PARENT;
			else if (!vkept(&v->recs[i])) {
				v->skipped++;
				v->nlink[i] = 0;
				v->rank[i] = NO_PARENT;
			} else if (!reached) {
				v->unreached++;
				v->nlink[i] = 0;
				v->rank[i] = NO_PARENT;
			} else
				v->rank[i] = next++;
		}
	}
	(void)gen;
	return (TESSERA_OK);
fail:
	tessera_version_free(v);
	return (err);
}

uint64_t
tessera_version_renumber(const tessera_version_t *v, uint64_t ino,
    uint64_t root_to, uint64_t first_free)
{
	int i = tessera_version_find(v, ino);
	uint64_t rank = 0;

	if (i < 0)
		return (0);
	if ((uint32_t)i == v->root)
		return (root_to);
	if (v->rank[i] == NO_PARENT)
		return (0);
	rank = v->rank[i];
	return (first_free + rank);
}

uint32_t
tessera_version_count(const tessera_version_t *v)
{
	if (v == NULL || v->n == 0)
		return (0);
	return (v->n - v->unreached - v->skipped - 1);
}

/* ── a version restored (backup.md §11.1, B1) ─────────────────────── */

int
tessera_version_restore_check(const tessera_version_restore_t *r)
{
	uint64_t count, end;

	if (r == NULL || r->w == NULL || r->v == NULL || r->store == NULL ||
	    r->policy == NULL || r->v->recs == NULL || r->v->rank == NULL)
		return (TESSERA_EINVAL);
	count = tessera_version_count(r->v);
	if (r->first_free < TESSERA_INODE_FIRST_USER || r->ino_limit == 0 ||
	    r->ino_limit > UINT32_MAX)
		return (TESSERA_EINVAL);
	end = r->first_free + count;           /* one past the last */
	if (end < r->first_free || end - 1 > r->ino_limit)
		return (TESSERA_ETOOBIG);
	if (r->root_to < TESSERA_INODE_ROOT_DIR || r->root_to > r->ino_limit ||
	    (r->root_to >= r->first_free && r->root_to < end))
		return (TESSERA_EINVAL);
	return (TESSERA_OK);
}

typedef struct {
	const char *name;
	uint64_t    ino;      /* the restore's number; 0 dropped */
	uint64_t    h;
	uint16_t    nl;
} vrent_t;

static int
vrent_cmp(const void *a, const void *b)
{
	const vrent_t *x = a, *y = b;

	if (x->h != y->h)
		return (x->h < y->h ? -1 : 1);
	if (x->nl != y->nl)
		return (x->nl < y->nl ? -1 : 1);
	return (memcmp(x->name, y->name, x->nl));
}

/* An entry's restore number: a dropped type is left out (0); any other
 * child that numbers to 0 is a version the load never checked. */
static int
vr_child(const tessera_version_restore_t *r, uint64_t ino, uint64_t *out)
{
	int c = tessera_version_find(r->v, ino);

	if (c < 0 && vbound(r->v, ino)) {
		*out = 0;                      /* left out, as a boundary */
		return (TESSERA_OK);
	}
	if (c < 0)
		return (TESSERA_ENOENT);
	if (!vkept(&r->v->recs[c])) {
		*out = 0;
		return (TESSERA_OK);
	}
	*out = tessera_version_renumber(r->v, ino, r->root_to, r->first_free);
	return (*out == 0 ? TESSERA_EINVAL : TESSERA_OK);
}

/* Finish a rebuilt manifest, seal it and hand it to the store. */
static int
vr_emit(const tessera_version_restore_t *r, tessera_manifest_builder_t *b,
    tessera_hash_t out)
{
	const tessera_ss_walk_t *w = r->w;
	uint8_t k[32], *buf = NULL, *sealed = NULL;
	tessera_hash_t id, again;
	size_t n = 0;
	int err;

	if ((err = tessera_group_domain_id_key(w->g, w->d, k)) != TESSERA_OK ||
	    (err = tessera_manifest_set_hash_alg(b, w->hash_alg)) !=
	    TESSERA_OK || (err = tessera_manifest_set_id_key(b, k)) !=
	    TESSERA_OK)
		goto out;
	(void)tessera_manifest_finalize(b, NULL, 0, &n, id);
	if (n == 0 || n > TESSERA_SS_MAX_PLAIN) {
		err = TESSERA_ETOOBIG;
		goto out;
	}
	buf = tessera_malloc(n);
	sealed = tessera_malloc(n + TESSERA_SEAL_OVERHEAD);
	if (buf == NULL || sealed == NULL) {
		err = TESSERA_ENOMEM;
		goto out;
	}
	if ((err = tessera_manifest_finalize(b, buf, n, &n, id)) != TESSERA_OK ||
	    (err = tessera_ss_seal_blob(w->g, w->d, w->hash_alg, buf, n, sealed,
	    again)) != TESSERA_OK)
		goto out;
	if (!tessera_ct_eq(id, again, 32)) {
		err = TESSERA_EAUTH;
		goto out;
	}
	if ((err = r->store(r->ctx, id, sealed, n + TESSERA_SEAL_OVERHEAD)) ==
	    TESSERA_OK)
		memcpy(out, id, 32);
out:
	tessera_wipe(k, sizeof(k));
	if (buf != NULL) {
		tessera_wipe(buf, n);
		tessera_free(buf);
	}
	if (sealed != NULL)
		tessera_free(sealed);
	return (err);
}

/* One node of a directory, rebuilt with the restore's numbers. `lo`..`hi`
 * (inclusive) is the name-hash range its parent routes to it; `may` the
 * kinds it may be; `steps` counts every node opened. */
static int
vr_node(const tessera_version_restore_t *r, const uint8_t *id, uint16_t may,
    uint32_t depth, uint64_t lo, uint64_t hi, uint32_t *steps,
    tessera_hash_t out)
{
	const tessera_ss_walk_t *w = r->w;
	tessera_manifest_parser_t *p = NULL;
	tessera_manifest_builder_t *b = NULL;
	vrent_t *e = NULL, *sorted = NULL;
	uint8_t *pt = NULL;
	size_t len = 0;
	uint32_t n, kind;
	int err, leaf = 0;

	if (depth >= TESSERA_RESTORE_DIR_DEPTH)
		return (TESSERA_ELOOP);
	if (++*steps > w->max_nodes)
		return (TESSERA_ETOOBIG);
	if ((err = wopen(w, id, &pt, &len)) != TESSERA_OK)
		return (err);
	if ((p = tessera_manifest_parse(pt, len)) == NULL) {
		err = TESSERA_ECORRUPT;
		goto out;
	}
	kind = tessera_manifest_parser_kind(p);
	if (kind >= 16 || (may & K(kind)) == 0) {
		err = TESSERA_ECORRUPT;
		goto out;
	}
	n = tessera_manifest_parser_count(p);
	if ((b = tessera_manifest_begin(kind)) == NULL) {
		err = TESSERA_ENOMEM;
		goto out;
	}
	if (kind == TESSERA_MFT_DIRECTORY_BTREE) {
		leaf = tessera_manifest_dir_btree_is_leaf(p);
		if (leaf < 0 || (err = tessera_manifest_dir_btree_set_leaf(b,
		    leaf)) != TESSERA_OK) {
			err = err != TESSERA_OK ? err : TESSERA_ECORRUPT;
			goto out;
		}
	}
	if (kind == TESSERA_MFT_DIRECTORY_2L ||
	    (kind == TESSERA_MFT_DIRECTORY_BTREE && !leaf)) {
		/* Inner shapes: each child rebuilt first, keys kept. */
		uint64_t prev = 0;
		for (uint32_t i = 0; ; i++) {
			tessera_hash_t child, nid;
			uint64_t key, clo, chi;
			if (kind == TESSERA_MFT_DIRECTORY_2L) {
				tessera_dir_bucket_record_t bk, nx;
				if (i >= n)
					break;
				if ((err = tessera_manifest_dir_bucket_at(p, i, &bk)) !=
				    TESSERA_OK)
					goto out;
				key = bk.first_name_hash;
				if (i > 0 && key <= prev) {
					err = TESSERA_ECORRUPT;   /* buckets ascend */
					goto out;
				}
				clo = i == 0 ? lo : key;
				chi = hi;
				if (i + 1 < n) {
					if ((err = tessera_manifest_dir_bucket_at(p, i + 1,
					    &nx)) != TESSERA_OK)
						goto out;
					if (nx.first_name_hash == 0) {
						err = TESSERA_ECORRUPT;
						goto out;
					}
					chi = nx.first_name_hash - 1;
				}
				memcpy(child, bk.bucket_manifest_hash, 32);
				if ((err = vr_node(r, child, W_BUCKET, depth + 1, clo,
				    chi, steps, nid)) != TESSERA_OK ||
				    (err = tessera_manifest_add_dir_bucket(b, key,
				    nid)) != TESSERA_OK)
					goto out;
				prev = key;
				continue;
			}
			err = tessera_manifest_dir_btree_inner_at(p, i, child);
			if (err == TESSERA_ENOENT) {
				err = TESSERA_OK;
				break;
			}
			if (err != TESSERA_OK ||
			    (err = tessera_manifest_dir_btree_inner_key_at(p, i,
			    &key)) != TESSERA_OK)
				goto out;
			if ((i > 0 && key <= prev) || key > hi ||
			    (i == 0 && key < lo)) {
				err = TESSERA_ECORRUPT;       /* keys ascend, in range */
				goto out;
			}
			clo = i == 0 ? lo : prev + 1;
			if ((err = vr_node(r, child, W_BTREE, depth + 1, clo, key,
			    steps, nid)) != TESSERA_OK ||
			    (err = tessera_manifest_dir_btree_add_inner(b, key,
			    nid)) != TESSERA_OK)
				goto out;
			prev = key;
		}
		err = vr_emit(r, b, out);
		goto out;
	}
	/* Entries: a flat directory or bucket, or a B-tree leaf. */
	if (kind != TESSERA_MFT_DIRECTORY && kind != TESSERA_MFT_DIRECTORY_BTREE) {
		err = TESSERA_ECORRUPT;
		goto out;
	}
	if (n > TESSERA_RESTORE_DIR_ENTRIES) {
		err = TESSERA_ETOOBIG;
		goto out;
	}
	e = tessera_malloc((size_t)(n ? n : 1) * sizeof(*e));
	sorted = tessera_malloc((size_t)(n ? n : 1) * sizeof(*e));
	if (e == NULL || sorted == NULL) {
		err = TESSERA_ENOMEM;
		goto out;
	}
	uint32_t k = 0;
	for (;; k++) {
		uint64_t ino;
		const char *name;
		uint16_t nl;
		if (leaf)
			err = tessera_manifest_dir_btree_leaf_at(p, k, &ino, &name,
			    &nl);
		else
			err = tessera_manifest_dirent_at(p, k, &ino, &name, &nl);
		if (err == TESSERA_ENOENT) {
			err = TESSERA_OK;
			break;
		}
		if (err != TESSERA_OK)
			goto out;
		if (k >= n) {
			err = TESSERA_ECORRUPT;       /* more than it says */
			goto out;
		}
		if (!vname_ok(name, nl)) {
			err = TESSERA_EINVAL;
			goto out;
		}
		e[k].name = name;
		e[k].nl = nl;
		e[k].h = tessera_dir_name_hash(name, nl);
		if (e[k].h < lo || e[k].h > hi) {
			err = TESSERA_ECORRUPT;       /* routed elsewhere */
			goto out;
		}
		if (leaf && k > 0 && e[k].h < e[k - 1].h) {
			err = TESSERA_ECORRUPT;       /* a leaf ascends */
			goto out;
		}
		if ((err = vr_child(r, ino, &e[k].ino)) != TESSERA_OK)
			goto out;
	}
	memcpy(sorted, e, (size_t)k * sizeof(*e));
	qsort(sorted, k, sizeof(*sorted), vrent_cmp);
	for (uint32_t i = 1; i < k; i++)
		if (vrent_cmp(&sorted[i - 1], &sorted[i]) == 0) {
			err = TESSERA_EEXIST;         /* one name twice */
			goto out;
		}
	for (uint32_t i = 0; i < k && err == TESSERA_OK; i++) {
		if (e[i].ino == 0)
			continue;
		err = leaf ? tessera_manifest_dir_btree_add_leaf(b, e[i].h,
		    e[i].ino, e[i].name, e[i].nl) :
		    tessera_manifest_add_dirent(b, e[i].ino, e[i].name, e[i].nl);
	}
	if (err == TESSERA_OK)
		err = vr_emit(r, b, out);
out:
	if (e != NULL)
		tessera_free(e);
	if (sorted != NULL)
		tessera_free(sorted);
	if (b != NULL)
		tessera_manifest_free(b);
	if (p != NULL)
		tessera_manifest_parser_free(p);
	wclose(pt, len);
	return (err);
}

int
tessera_version_restore_record(const tessera_version_restore_t *r,
    uint32_t i, tessera_inode_record_t *out)
{
	const tessera_version_t *v;
	tessera_inode_record_t rec;
	uint32_t steps = 0;
	int err;

	if ((err = tessera_version_restore_check(r)) != TESSERA_OK)
		return (err);
	v = r->v;
	if (out == NULL || i >= v->n)
		return (TESSERA_EINVAL);
	if (i != v->root && v->rank[i] == NO_PARENT)
		return (TESSERA_ENOENT);           /* dropped: not restored */
	rec = v->recs[i];
	rec.inode_no = i == v->root ? r->root_to :
	    r->first_free + v->rank[i];
	rec.nlink = v->nlink[i];
	rec.quota_domain = r->quota_domain;
	if ((rec.mode & M_FMT) != M_DIR)
		rec.parent_dir_inode = 0;
	else if (i == v->root)
		rec.parent_dir_inode = (uint32_t)r->root_parent;
	else
		rec.parent_dir_inode = (uint32_t)tessera_version_renumber(v,
		    v->recs[v->parent[i]].inode_no, r->root_to, r->first_free);
	if ((err = tessera_inode_restore_clean(&rec, r->policy)) != TESSERA_OK)
		goto out;
	switch (rec.mode & M_FMT) {
	case M_DIR:
		if (!tessera_ct_eq(rec.manifest_hash, ZERO32, 32))
			err = vr_node(r, rec.manifest_hash, W_DIR, 0, 0,
			    UINT64_MAX, &steps, rec.manifest_hash);
		break;
	case M_LNK: {
		tessera_manifest_parser_t *p;
		const uint8_t *t;
		uint8_t *pt = NULL;
		size_t len = 0, tl = 0;
		if ((err = wopen(r->w, rec.manifest_hash, &pt, &len)) !=
		    TESSERA_OK)
			break;
		p = tessera_manifest_parse(pt, len);
		if (p == NULL ||
		    tessera_manifest_parser_kind(p) != TESSERA_MFT_SYMLINK ||
		    tessera_manifest_inline_data(p, &t, &tl) != TESSERA_OK ||
		    !tessera_restore_symlink_ok(t, tl, &rec))
			err = TESSERA_EINVAL;
		if (p != NULL)
			tessera_manifest_parser_free(p);
		wclose(pt, len);
		break;
	}
	default:
		break;
	}
out:
	if (err == TESSERA_OK)
		*out = rec;
	tessera_wipe(&rec, sizeof(rec));
	return (err);
}

/* ── versions on a backup disk ────────────────────────────────────── */

static const char VPREFIX[] = "backup/";

static void
vhex(uint64_t v, char *out)
{
	static const char d[] = "0123456789abcdef";
	for (int i = 15; i >= 0; i--) {
		out[i] = d[v & 15];
		v >>= 4;
	}
}

static int
vunhex(const char *in, uint64_t *v)
{
	uint64_t x = 0;
	for (int i = 0; i < 16; i++) {
		char c = in[i];
		uint64_t n;
		if (c >= '0' && c <= '9')
			n = (uint64_t)(c - '0');
		else if (c >= 'a' && c <= 'f')
			n = (uint64_t)(c - 'a' + 10);
		else
			return (0);
		x = (x << 4) | n;
	}
	*v = x;
	return (1);
}

void
tessera_version_name(uint64_t group, uint64_t domain, uint64_t generation,
    char out[TESSERA_VERSION_NAME_LEN])
{
	memcpy(out, VPREFIX, 7);
	vhex(group, out + 7);
	out[23] = '/';
	vhex(domain, out + 24);
	out[40] = '/';
	vhex(generation, out + 41);
}

int
tessera_version_name_parse(const char *name, size_t len, uint64_t *group,
    uint64_t *domain, uint64_t *generation)
{
	uint64_t g, d, n;

	if (name == NULL || len != TESSERA_VERSION_NAME_LEN ||
	    memcmp(name, VPREFIX, 7) != 0 || name[23] != '/' ||
	    name[40] != '/' || !vunhex(name + 7, &g) ||
	    !vunhex(name + 24, &d) || !vunhex(name + 41, &n) || g == 0 ||
	    d == 0)
		return (0);
	if (group != NULL)
		*group = g;
	if (domain != NULL)
		*domain = d;
	if (generation != NULL)
		*generation = n;
	return (1);
}

/* ── a backup volume's version roots (backup.md §12.3, §12.4) ──────── */

static int
groot_cmp(const char *a, size_t al, const char *b, size_t bl)
{
	int c = memcmp(a, b, al < bl ? al : bl);

	if (c != 0)
		return (c);
	return (al < bl ? -1 : al > bl ? 1 : 0);
}

int
tessera_gc_roots_edit(const tessera_manifest_parser_t *old,
    const tessera_gc_root_t *add, const char *drop, size_t drop_len,
    tessera_manifest_builder_t *b)
{
	tessera_gc_root_t e;
	int added = (add == NULL), dropped = (drop == NULL), rc;

	if (b == NULL || (drop != NULL && drop_len == 0))
		return (TESSERA_EINVAL);
	if (old != NULL &&
	    tessera_manifest_parser_kind(old) != TESSERA_MFT_GC_ROOT_LIST)
		return (TESSERA_ECORRUPT);
	for (uint32_t i = 0; old != NULL; i++) {
		rc = tessera_manifest_gc_root_at(old, i, &e);
		if (rc == TESSERA_ENOENT)
			break;
		if (rc != TESSERA_OK)
			return (rc);
		if (!added) {
			int c = groot_cmp(add->name, add->name_len, e.name,
			    e.name_len);
			if (c == 0)
				return (TESSERA_EEXIST);
			if (c < 0) {
				if ((rc = tessera_manifest_add_gc_root(b, add)) !=
				    TESSERA_OK)
					return (rc);
				added = 1;
			}
		}
		if (!dropped && groot_cmp(drop, drop_len, e.name,
		    e.name_len) == 0) {
			dropped = 1;
			continue;
		}
		if ((rc = tessera_manifest_add_gc_root(b, &e)) != TESSERA_OK)
			return (rc);
	}
	if (!added && (rc = tessera_manifest_add_gc_root(b, add)) != TESSERA_OK)
		return (rc);
	return (dropped ? TESSERA_OK : TESSERA_ENOENT);
}

int
tessera_version_roots(const tessera_manifest_parser_t *p, uint64_t group,
    uint64_t domain, tessera_version_root_t *out, uint32_t cap, uint32_t *n)
{
	tessera_gc_root_t e;
	uint64_t g, d, gen;
	uint32_t total = 0, k = 0;
	int rc;

	if (n == NULL || group == 0 || domain == 0 || (cap > 0 && out == NULL))
		return (TESSERA_EINVAL);
	*n = 0;
	if (p == NULL)
		return (TESSERA_OK);
	if (tessera_manifest_parser_kind(p) != TESSERA_MFT_GC_ROOT_LIST)
		return (TESSERA_ECORRUPT);
	/* Two passes: count, then fill newest first. */
	for (int pass = 0; pass < 2; pass++) {
		k = 0;
		for (uint32_t i = 0;; i++) {
			rc = tessera_manifest_gc_root_at(p, i, &e);
			if (rc == TESSERA_ENOENT)
				break;
			if (rc != TESSERA_OK)
				return (rc);
			if ((e.flags & TESSERA_GC_ROOT_VERSION) == 0)
				continue;
			if (!tessera_version_name_parse(e.name, e.name_len, &g,
			    &d, &gen) || gen == 0)
				return (TESSERA_ECORRUPT);
			if (g != group || d != domain)
				continue;
			/* tessera_manifest_gc_root_at refuses a list out of
			 * name order, and fixed-width hex names order one
			 * domain's roots by generation: ascending here. */
			if (pass == 1 && total - 1 - k < cap) {
				tessera_version_root_t *o = &out[total - 1 - k];
				o->generation = gen;
				o->created_at_ns = e.created_at_ns;
				memcpy(o->set, e.pinned_hash, 32);
			}
			k++;
		}
		total = k;
	}
	*n = total;
	return (TESSERA_OK);
}

int
tessera_version_domains(const tessera_manifest_parser_t *p, uint64_t group,
    uint64_t *out, uint32_t cap, uint32_t *n)
{
	tessera_gc_root_t e;
	uint64_t g, d, last = 0;
	int rc;

	if (n == NULL || group == 0 || (cap > 0 && out == NULL))
		return (TESSERA_EINVAL);
	*n = 0;
	if (p == NULL)
		return (TESSERA_OK);
	if (tessera_manifest_parser_kind(p) != TESSERA_MFT_GC_ROOT_LIST)
		return (TESSERA_ECORRUPT);
	for (uint32_t i = 0;; i++) {
		rc = tessera_manifest_gc_root_at(p, i, &e);
		if (rc == TESSERA_ENOENT)
			return (TESSERA_OK);
		if (rc != TESSERA_OK)
			return (rc);
		if ((e.flags & TESSERA_GC_ROOT_VERSION) == 0)
			continue;
		if (!tessera_version_name_parse(e.name, e.name_len, &g, &d,
		    NULL))
			return (TESSERA_ECORRUPT);
		/* Names are in order, so one group's domains come ascending
		 * and each one's versions together. */
		if (g != group || d == last)
			continue;
		if (*n < cap)
			out[*n] = d;
		(*n)++;
		last = d;
	}
}

int
tessera_gc_roots_drop_group(const tessera_manifest_parser_t *old,
    uint64_t group, tessera_manifest_builder_t *b, uint32_t *dropped)
{
	tessera_gc_root_t e;
	uint64_t g;
	int rc;

	if (b == NULL || dropped == NULL || group == 0)
		return (TESSERA_EINVAL);
	*dropped = 0;
	if (old == NULL)
		return (TESSERA_OK);
	if (tessera_manifest_parser_kind(old) != TESSERA_MFT_GC_ROOT_LIST)
		return (TESSERA_ECORRUPT);
	for (uint32_t i = 0;; i++) {
		rc = tessera_manifest_gc_root_at(old, i, &e);
		if (rc == TESSERA_ENOENT)
			return (TESSERA_OK);
		if (rc != TESSERA_OK)
			return (rc);
		if ((e.flags & TESSERA_GC_ROOT_VERSION) != 0) {
			if (!tessera_version_name_parse(e.name, e.name_len, &g,
			    NULL, NULL))
				return (TESSERA_ECORRUPT);
			if (g == group) {
				(*dropped)++;
				continue;
			}
		}
		if ((rc = tessera_manifest_add_gc_root(b, &e)) != TESSERA_OK)
			return (rc);
	}
}
