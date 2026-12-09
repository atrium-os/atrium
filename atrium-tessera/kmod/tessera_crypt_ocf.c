/*
 * tessera_crypt_ocf.c — the kernel backend for tessera/crypt.h over OCF
 * (docs/spec/tessera-encryption.md §5.1, E1).
 *
 * Sets of three OCF sessions, made once at module load with no key (each
 * request carries its own in crp_cipher_key, which ossl(4), armv8crypto/aesni
 * and cryptosoft all honour):
 *
 *   - AES-256-GCM, 12-byte IV, 16-byte tag (XAES's inner AEAD; the key is
 *     the per-nonce derived Kx, so a per-request key is the only way);
 *   - ChaCha20-Poly1305, 12-byte IV (XChaCha's inner AEAD after HChaCha20);
 *   - AES-256-CBC, used one block at a time with a zero IV, which is AES-256
 *     on that block: XAES's key derivation needs two such blocks per unit.
 *
 * The drivers are the constant-time ones OCF picks (ossl(4)'s OpenSSL
 * assembly, the AES instructions); nothing here implements a cipher.
 * Requests are dispatched and waited for (the fs calls seal/open from
 * contexts that may sleep), so the backend works with a synchronous or an
 * asynchronous driver.
 *
 * ★ ONE REQUEST PER SESSION AT A TIME. armv8crypto and aesni apply a
 * request's crp_cipher_key by rewriting the SESSION's key schedule
 * (armv8_crypto_cipher_setup(ses, ...)), unlocked, and then encrypt from
 * it. Every XAES unit has its own derived key, so two threads sharing a
 * session seal or open under each other's key: a node written that way
 * carries a tag no reader can reproduce, and an open of a good node fails.
 * Measured as EAUTH on metadata the writer itself had just written and on
 * pack fronts nothing overwrote, only under concurrent load. So the
 * sessions come in slots (one per CPU, capped), each slot held under its
 * own sx lock for the whole request.
 *
 * Before installing, the backend runs the XAES-256-GCM (c2sp.org) and
 * XChaCha20-Poly1305 (draft-irtf-cfrg-xchacha §A.3.1) known answers through
 * the full tessera_aead_* path. If OCF has no driver or a vector fails, no
 * backend is installed and a sealed mount gets ENOTIMPL; unsealed volumes
 * are unaffected.
 */
#include <sys/param.h>
#include <sys/systm.h>
#include <sys/bus.h>
#include <sys/kernel.h>
#include <sys/lock.h>
#include <sys/mutex.h>
#include <sys/sx.h>
#include <sys/smp.h>
#include <sys/pcpu.h>
#include <sys/uio.h>
#include <sys/libkern.h>
#include <machine/atomic.h>

#include <opencrypto/cryptodev.h>

#include "tessera/crypt.h"
#include "tessera/error.h"

#include "tessera_crypt_ocf.h"

#define OCF_SLOTS_MAX 16

struct ocf_slot {
	struct sx        lock;
	struct mtx       wait_lock;
	crypto_session_t gcm, cp, cbc;
	volatile int     done;
	volatile int     waiting;
};

static struct ocf_slot ocf_slots[OCF_SLOTS_MAX];
static volatile int ocf_nslots;
static int ocf_locks_init;
static int ocf_ready;

enum { OCF_GCM, OCF_CP, OCF_CBC };

/* A free slot, locked: try each from this CPU's, else wait on this CPU's. */
static struct ocf_slot *
ocf_slot_get(void)
{
	int n = atomic_load_acq_int(&ocf_nslots);
	int start = (int)(curcpu % (u_int)n);

	for (int i = 0; i < n; i++) {
		struct ocf_slot *sl = &ocf_slots[(start + i) % n];

		if (sx_try_xlock(&sl->lock))
			return (sl);
	}
	sx_xlock(&ocf_slots[start].lock);
	return (&ocf_slots[start]);
}

static void
ocf_slot_put(struct ocf_slot *sl)
{
	sx_xunlock(&sl->lock);
}

static crypto_session_t
ocf_slot_session(const struct ocf_slot *sl, int which)
{
	switch (which) {
	case OCF_GCM: return (sl->gcm);
	case OCF_CP:  return (sl->cp);
	default:      return (sl->cbc);
	}
}

static int
ocf_cb(struct cryptop *crp)
{
	struct ocf_slot *sl = crp->crp_opaque;

	atomic_store_rel_int(&sl->done, 1);
	atomic_thread_fence_seq_cst();
	if (atomic_load_acq_int(&sl->waiting) != 0) {
		mtx_lock(&sl->wait_lock);
		wakeup(sl);
		mtx_unlock(&sl->wait_lock);
	}
	return (0);
}

/* Dispatch and wait; skip mutex/wakeup completely when the driver completes
 * synchronously inside crypto_dispatch() (`CRYPTO_F_CBIFSYNC`). */
static int
ocf_run(struct ocf_slot *sl, struct cryptop *crp)
{
	int error;

	crp->crp_callback = ocf_cb;
	crp->crp_opaque = sl;
	crp->crp_flags |= CRYPTO_F_CBIFSYNC;
	for (;;) {
		sl->waiting = 0;
		atomic_store_rel_int(&sl->done, 0);
		error = crypto_dispatch(crp);
		if (error != 0)
			break;
		if (atomic_load_acq_int(&sl->done) == 0) {
			mtx_lock(&sl->wait_lock);
			atomic_store_rel_int(&sl->waiting, 1);
			atomic_thread_fence_seq_cst();
			while (atomic_load_acq_int(&sl->done) == 0)
				mtx_sleep(sl, &sl->wait_lock, 0, "tsocf", 0);
			sl->waiting = 0;
			mtx_unlock(&sl->wait_lock);
		}
		if (crp->crp_etype == EAGAIN) {
			/* the driver went away and OCF moved the session */
			crp->crp_etype = 0;
			continue;
		}
		error = crp->crp_etype;
		break;
	}
	return (error);
}

static int
ocf_aes256_ecb(const uint8_t key[32], const uint8_t *in, uint8_t *out,
    size_t nblocks)
{
	struct cryptop crp;
	struct ocf_slot *sl;
	int error = 0;

	if (!ocf_ready)
		return (TESSERA_ENOTIMPL);
	sl = ocf_slot_get();
	for (size_t i = 0; i < nblocks && error == 0; i++) {
		crypto_initreq(&crp, sl->cbc);
		crp.crp_op = CRYPTO_OP_ENCRYPT;
		crp.crp_flags = CRYPTO_F_IV_SEPARATE;
		memset(crp.crp_iv, 0, 16);
		crp.crp_cipher_key = key;
		crypto_use_buf(&crp, __DECONST(void *, in + 16 * i), 16);
		if (in != out)
			crypto_use_output_buf(&crp, out + 16 * i, 16);
		crp.crp_payload_start = 0;
		crp.crp_payload_length = 16;
		error = ocf_run(sl, &crp);
		crypto_destroyreq(&crp);
	}
	ocf_slot_put(sl);
	explicit_bzero(&crp, sizeof(crp));
	return (error == 0 ? TESSERA_OK : TESSERA_EIO);
}

/* Which slot session serves `alg`; -1 for none. */
static int
ocf_aead_session(uint32_t alg)
{
	switch (alg) {
	case TESSERA_AEAD96_AES_256_GCM:       return (OCF_GCM);
	case TESSERA_AEAD96_CHACHA20_POLY1305: return (OCF_CP);
	default:                               return (-1);
	}
}

static void
ocf_aead_prep(struct cryptop *crp, int op, const uint8_t key[32],
    const uint8_t nonce[12], const uint8_t *aad, size_t aad_len, size_t len)
{
	crp->crp_op = op;
	crp->crp_flags = CRYPTO_F_IV_SEPARATE;
	memcpy(crp->crp_iv, nonce, 12);
	crp->crp_cipher_key = key;
	crp->crp_aad = aad_len > 0 ? __DECONST(void *, aad) : NULL;
	crp->crp_aad_length = (int)aad_len;
	crp->crp_payload_start = 0;
	crp->crp_payload_length = (int)len;
	crp->crp_digest_start = (int)len;
}

static int
ocf_seal(uint32_t alg, const uint8_t key[32], const uint8_t nonce[12],
    const uint8_t *aad, size_t aad_len, const uint8_t *pt, size_t len,
    uint8_t *ct, uint8_t tag[16])
{
	int s = ocf_aead_session(alg);
	struct cryptop crp;
	struct iovec out_iov[2];
	struct uio out_uio;
	struct ocf_slot *sl;
	int error;

	if (!ocf_ready)
		return (TESSERA_ENOTIMPL);
	if (s < 0)
		return (TESSERA_EINCOMPAT);
	if (len > INT_MAX - 16 || aad_len > INT_MAX)
		return (TESSERA_ETOOBIG);

	memset(&out_uio, 0, sizeof(out_uio));
	if (len > 0) {
		out_iov[0].iov_base = ct;
		out_iov[0].iov_len = len;
		out_iov[1].iov_base = tag;
		out_iov[1].iov_len = 16;
		out_uio.uio_iovcnt = 2;
	} else {
		out_iov[0].iov_base = tag;
		out_iov[0].iov_len = 16;
		out_uio.uio_iovcnt = 1;
	}
	out_uio.uio_iov = out_iov;
	out_uio.uio_resid = (ssize_t)(len + 16);
	out_uio.uio_segflg = UIO_SYSSPACE;
	out_uio.uio_rw = UIO_WRITE;

	sl = ocf_slot_get();
	crypto_initreq(&crp, ocf_slot_session(sl, s));
	ocf_aead_prep(&crp, CRYPTO_OP_ENCRYPT | CRYPTO_OP_COMPUTE_DIGEST,
	    key, nonce, aad, aad_len, len);
	if (len > 0 && pt != ct) {
		crypto_use_buf(&crp, __DECONST(void *, pt), (int)len);
		crypto_use_output_uio(&crp, &out_uio);
	} else {
		crypto_use_uio(&crp, &out_uio);
	}
	error = ocf_run(sl, &crp);
	crypto_destroyreq(&crp);
	ocf_slot_put(sl);
	return (error == 0 ? TESSERA_OK :
	    error == EFBIG ? TESSERA_ETOOBIG : TESSERA_EIO);
}

static int
ocf_open(uint32_t alg, const uint8_t key[32], const uint8_t nonce[12],
    const uint8_t *aad, size_t aad_len, const uint8_t *ct, size_t len,
    const uint8_t tag[16], uint8_t *pt)
{
	int s = ocf_aead_session(alg);
	struct cryptop crp;
	struct iovec in_iov[2];
	struct uio in_uio;
	struct ocf_slot *sl;
	int error;

	if (!ocf_ready)
		return (TESSERA_ENOTIMPL);
	if (s < 0)
		return (TESSERA_EINCOMPAT);
	if (len > INT_MAX - 16 || aad_len > INT_MAX)
		return (TESSERA_ETOOBIG);

	memset(&in_uio, 0, sizeof(in_uio));
	if (len > 0) {
		in_iov[0].iov_base = __DECONST(void *, ct);
		in_iov[0].iov_len = len;
		in_iov[1].iov_base = __DECONST(void *, tag);
		in_iov[1].iov_len = 16;
		in_uio.uio_iovcnt = 2;
	} else {
		in_iov[0].iov_base = __DECONST(void *, tag);
		in_iov[0].iov_len = 16;
		in_uio.uio_iovcnt = 1;
	}
	in_uio.uio_iov = in_iov;
	in_uio.uio_resid = (ssize_t)(len + 16);
	in_uio.uio_segflg = UIO_SYSSPACE;
	in_uio.uio_rw = UIO_READ;

	sl = ocf_slot_get();
	crypto_initreq(&crp, ocf_slot_session(sl, s));
	ocf_aead_prep(&crp, CRYPTO_OP_DECRYPT | CRYPTO_OP_VERIFY_DIGEST,
	    key, nonce, aad, aad_len, len);
	crypto_use_uio(&crp, &in_uio);
	if (len > 0 && ct != pt)
		crypto_use_output_buf(&crp, pt, (int)len);
	error = ocf_run(sl, &crp);
	crypto_destroyreq(&crp);
	ocf_slot_put(sl);
	if (error == 0)
		return (TESSERA_OK);
	if (len > 0)
		tessera_wipe(pt, len);
	/* EBADMSG is a tag mismatch; anything else is still not plaintext */
	return (error == EFBIG ? TESSERA_ETOOBIG : TESSERA_EAUTH);
}

static void
ocf_random(uint8_t *buf, size_t len)
{
	arc4random_buf(buf, len);
}

static const tessera_crypt_backend_t ocf_backend = {
	.aes256_ecb  = ocf_aes256_ecb,
	.aead96_seal = ocf_seal,
	.aead96_open = ocf_open,
	.random      = ocf_random,
};

/* ── known answers ─────────────────────────────────────────────────── */

static int
hexval(char c)
{
	if (c >= '0' && c <= '9') return (c - '0');
	if (c >= 'a' && c <= 'f') return (c - 'a' + 10);
	return (-1);
}

static size_t
unhex(uint8_t *o, size_t cap, const char *h)
{
	size_t n = 0;

	while (h[0] != '\0' && h[1] != '\0' && n < cap) {
		o[n++] = (uint8_t)(hexval(h[0]) << 4 | hexval(h[1]));
		h += 2;
	}
	return (n);
}

/* Seal under the vector's nonce, compare ct|tag, open it back, and check a
 * flipped tag bit is refused. 0 when all hold. */
static int
kat_one(uint32_t suite, const uint8_t key[32], const uint8_t nonce[24],
    const uint8_t *aad, size_t aad_len, const uint8_t *pt, size_t len,
    const char *want_hex)
{
	uint8_t want[160], ct[128], tag[16], back[128];
	tessera_aead_key_t k;
	int bad = 0;

	if (len > sizeof ct || unhex(want, sizeof want, want_hex) != len + 16)
		return (1);
	if (tessera_aead_key_init(&k, suite, key) != TESSERA_OK)
		return (1);
	if (tessera_aead_seal_nonce(&k, nonce, aad, aad_len, pt, len, ct,
	    tag) != TESSERA_OK || memcmp(ct, want, len) != 0 ||
	    memcmp(tag, want + len, 16) != 0)
		bad = 1;
	if (!bad && (tessera_aead_open(&k, nonce, aad, aad_len, ct, len, tag,
	    back) != TESSERA_OK || memcmp(back, pt, len) != 0))
		bad = 1;
	tag[5] ^= 0x10;
	if (!bad && tessera_aead_open(&k, nonce, aad, aad_len, ct, len, tag,
	    back) != TESSERA_EAUTH)
		bad = 1;
	tag[5] ^= 0x10;
	/* Exercise in-place (pt == ct) and zero-length AAD-only buffer paths. */
	if (!bad && len > 0) {
		uint8_t inplace[128], itag[16], empty_tag[16];

		memcpy(inplace, pt, len);
		if (tessera_aead_seal_nonce(&k, nonce, aad, aad_len, inplace,
		    len, inplace, itag) != TESSERA_OK ||
		    memcmp(inplace, want, len) != 0 ||
		    memcmp(itag, want + len, 16) != 0 ||
		    tessera_aead_open(&k, nonce, aad, aad_len, inplace, len,
		    itag, inplace) != TESSERA_OK ||
		    memcmp(inplace, pt, len) != 0)
			bad = 1;
		if (!bad && (tessera_aead_seal_nonce(&k, nonce, aad, aad_len,
		    NULL, 0, NULL, empty_tag) != TESSERA_OK ||
		    tessera_aead_open(&k, nonce, aad, aad_len, NULL, 0,
		    empty_tag, NULL) != TESSERA_OK))
			bad = 1;
		empty_tag[0] ^= 0x01;
		if (!bad && tessera_aead_open(&k, nonce, aad, aad_len, NULL, 0,
		    empty_tag, NULL) != TESSERA_EAUTH)
			bad = 1;
	}
	tessera_aead_key_clear(&k);
	return (bad);
}

static int
ocf_kat(void)
{
	static const char sunscreen[] = "Ladies and Gentlemen of the class of "
	    "'99: If I could offer you only one tip for the future, sunscreen "
	    "would be it.";
	uint8_t key[32], nonce[24], aad[12];
	int bad = 0;

	/* c2sp.org/XAES-256-GCM, both vectors */
	memcpy(nonce, "ABCDEFGHIJKLMNOPQRSTUVWX", 24);
	memset(key, 0x01, 32);
	bad |= kat_one(TESSERA_SUITE_XAES_256_GCM, key, nonce, NULL, 0,
	    (const uint8_t *)"XAES-256-GCM", 12,
	    "ce546ef63c9cc60765923609b33a9a1974e96e52daf2fcf7075e2271");
	memset(key, 0x03, 32);
	bad |= kat_one(TESSERA_SUITE_XAES_256_GCM, key, nonce,
	    (const uint8_t *)"c2sp.org/XAES-256-GCM", 21,
	    (const uint8_t *)"XAES-256-GCM", 12,
	    "986ec1832593df5443a179437fd083bf3fdb41abd740a21f71eb769d") << 1;

	/* draft-irtf-cfrg-xchacha-03 §A.3.1 */
	unhex(key, 32,
	    "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
	unhex(nonce, 24, "404142434445464748494a4b4c4d4e4f5051525354555657");
	unhex(aad, 12, "50515253c0c1c2c3c4c5c6c7");
	bad |= kat_one(TESSERA_SUITE_XCHACHA20_POLY1305, key, nonce, aad, 12,
	    (const uint8_t *)sunscreen, sizeof sunscreen - 1,
	    "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb"
	    "731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b452"
	    "2f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff9"
	    "21f9664c97637da9768812f615c68b13b52e"
	    "c0875924c1c7987947deafd8780acf49") << 2;
	return (bad);
}

/* ── install / remove ──────────────────────────────────────────────── */

static int
ocf_newsession(crypto_session_t *s, int mode, int alg, int ivlen, int mlen)
{
	struct crypto_session_params csp;

	memset(&csp, 0, sizeof csp);
	csp.csp_mode = mode;
	csp.csp_flags = CSP_F_SEPARATE_OUTPUT |
	    (mode == CSP_MODE_AEAD ? CSP_F_SEPARATE_AAD : 0);
	csp.csp_cipher_alg = alg;
	csp.csp_cipher_klen = 32;
	csp.csp_cipher_key = NULL;      /* per request */
	csp.csp_ivlen = ivlen;
	csp.csp_auth_mlen = mlen;
	return (crypto_newsession(s, &csp,
	    CRYPTOCAP_F_HARDWARE | CRYPTOCAP_F_SOFTWARE));
}

static void
ocf_free_sessions(void)
{
	int n = atomic_load_acq_int(&ocf_nslots);

	for (int i = 0; i < n; i++) {
		struct ocf_slot *sl = &ocf_slots[i];

		if (sl->gcm != NULL) crypto_freesession(sl->gcm);
		if (sl->cp != NULL)  crypto_freesession(sl->cp);
		if (sl->cbc != NULL) crypto_freesession(sl->cbc);
		sl->gcm = sl->cp = sl->cbc = NULL;
	}
	atomic_store_rel_int(&ocf_nslots, 0);
	if (ocf_locks_init) {
		for (int i = 0; i < OCF_SLOTS_MAX; i++) {
			mtx_destroy(&ocf_slots[i].wait_lock);
			sx_destroy(&ocf_slots[i].lock);
		}
		ocf_locks_init = 0;
	}
}

static const char *
ocf_driver(crypto_session_t s)
{
	device_t d = crypto_find_device_byhid((int)crypto_ses2hid(s));

	return (d != NULL ? device_get_nameunit(d) : "?");
}

static int
ocf_init_slot_sessions(struct ocf_slot *sl)
{
	int error;

	error = ocf_newsession(&sl->gcm, CSP_MODE_AEAD,
	    CRYPTO_AES_NIST_GCM_16, 12, 16);
	if (error == 0)
		error = ocf_newsession(&sl->cp, CSP_MODE_AEAD,
		    CRYPTO_CHACHA20_POLY1305, 12, 16);
	if (error == 0)
		error = ocf_newsession(&sl->cbc, CSP_MODE_CIPHER,
		    CRYPTO_AES_CBC, 16, 0);
	if (error != 0) {
		if (sl->gcm != NULL) crypto_freesession(sl->gcm);
		if (sl->cp != NULL)  crypto_freesession(sl->cp);
		if (sl->cbc != NULL) crypto_freesession(sl->cbc);
		sl->gcm = sl->cp = sl->cbc = NULL;
	}
	return (error);
}

int
tessera_crypt_ocf_install(void)
{
	int error = 0, kat, n;

	for (int i = 0; i < OCF_SLOTS_MAX; i++) {
		memset(&ocf_slots[i], 0, sizeof(ocf_slots[i]));
		sx_init(&ocf_slots[i].lock, "tessera_ocf_slot");
		mtx_init(&ocf_slots[i].wait_lock, "tessera_ocf_wait", NULL,
		    MTX_DEF);
	}
	ocf_locks_init = 1;

	n = mp_ncpus < 1 ? 1 : mp_ncpus > OCF_SLOTS_MAX ? OCF_SLOTS_MAX :
	    mp_ncpus;
	for (int i = 0; i < n && error == 0; i++) {
		error = ocf_init_slot_sessions(&ocf_slots[i]);
		if (error == 0)
			atomic_store_rel_int(&ocf_nslots, i + 1);
	}
	if (error != 0) {
		printf("tessera_fs: no OCF driver for sealed volumes (%d); "
		    "sealed mounts disabled\n", error);
		ocf_free_sessions();
		return (error);
	}
	ocf_ready = 1;
	tessera_crypt_set_backend(&ocf_backend);
	kat = ocf_kat();
	if (kat != 0) {
		printf("tessera_fs: crypto known-answer tests FAILED (mask %#x); "
		    "sealed mounts disabled\n", kat);
		tessera_crypt_ocf_remove();
		return (EIO);
	}
	printf("tessera_fs: sealed volumes ready (OCF: %s, %s; %d session "
	    "slots)\n", ocf_driver(ocf_slots[0].gcm), ocf_driver(ocf_slots[0].cp),
	    atomic_load_acq_int(&ocf_nslots));
	return (0);
}

/*
 * On arm64 (without EARLY_AP_STARTUP), VFS initialization runs before SI_SUB_SMP
 * so mp_ncpus is 1 during tessera_crypt_ocf_install(). Expand per-CPU OCF slots
 * once APs come online so sealed rootfs and /var I/O scales across all cores.
 */
static void
tessera_crypt_ocf_smp_expand(void *arg __unused)
{
	int target, cur;

	if (!ocf_ready || !ocf_locks_init)
		return;
	target = mp_ncpus < 1 ? 1 : mp_ncpus > OCF_SLOTS_MAX ? OCF_SLOTS_MAX :
	    mp_ncpus;
	cur = atomic_load_acq_int(&ocf_nslots);
	if (target <= cur)
		return;
	for (int i = cur; i < target; i++) {
		if (ocf_init_slot_sessions(&ocf_slots[i]) != 0)
			break;
		atomic_store_rel_int(&ocf_nslots, i + 1);
	}
	printf("tessera_fs: OCF slots expanded to %d (mp_ncpus=%d)\n",
	    atomic_load_acq_int(&ocf_nslots), mp_ncpus);
}
SYSINIT(tessera_ocf_smp, SI_SUB_SMP, SI_ORDER_ANY,
    tessera_crypt_ocf_smp_expand, NULL);

void
tessera_crypt_ocf_remove(void)
{
	tessera_crypt_set_backend(NULL);
	ocf_ready = 0;
	ocf_free_sessions();
}
