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

	if (in == NULL || o == NULL || o->g == NULL || o->have == NULL ||
	    o->store == NULL || o->discard == NULL)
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
		    count == UINT32_MAX ||
		    (o->max_records != 0 && count >= o->max_records)) {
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
		if (o->max_bytes != 0 && bytes > o->max_bytes) {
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

int
tessera_inode_set_encode(uint64_t generation, uint64_t root_inode,
    const tessera_inode_set_entry_t *e, uint32_t n, uint8_t *out,
    size_t cap, size_t *len)
{
	size_t need = TESSERA_INODE_SET_HDR + (size_t)n * TESSERA_INODE_SET_ENTRY;

	if ((e == NULL && n > 0) || out == NULL || len == NULL ||
	    n > TESSERA_INODE_SET_MAX || cap < need)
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
	for (uint32_t i = 0; i < n; i++) {
		uint8_t *p = out + TESSERA_INODE_SET_HDR +
		    (size_t)i * TESSERA_INODE_SET_ENTRY;
		put64(p, e[i].range);
		memcpy(p + 8, e[i].chunk, 32);
	}
	*len = need;
	return (TESSERA_OK);
}

int
tessera_inode_set_decode(const uint8_t *in, size_t len, uint64_t *generation,
    uint64_t *root_inode, tessera_inode_set_entry_t *out, uint32_t cap,
    uint32_t *n)
{
	uint32_t count;

	if (in == NULL || generation == NULL || root_inode == NULL ||
	    n == NULL || len < TESSERA_INODE_SET_HDR ||
	    memcmp(in, SET_MAGIC, 4) != 0 || get32(in + 4) != FMT_VERSION)
		return (TESSERA_EINVAL);
	for (size_t i = 28; i < TESSERA_INODE_SET_HDR; i++)
		if (in[i] != 0)
			return (TESSERA_EINVAL);
	count = get32(in + 24);
	if (count > TESSERA_INODE_SET_MAX || count > cap ||
	    (count > 0 && out == NULL) ||
	    len != TESSERA_INODE_SET_HDR + (size_t)count * TESSERA_INODE_SET_ENTRY)
		return (TESSERA_EINVAL);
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
