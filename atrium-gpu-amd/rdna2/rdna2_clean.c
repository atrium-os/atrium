/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_clean.c — the cleaner: before a queue passes to another owner, a
 * kernel dispatch on it clears what shaders leave behind on the shader
 * cores, which nothing else clears between VMIDs on gfx1036 (si_leftover;
 * docs/design/rdna2-shared-gfx-queue.md §0, §3): all LDS of the WGP, every
 * VGPR and every SGPR. Two dispatches, VMID 0, code in a GART page
 * (rdna2_clean_gfx1036.h):
 *
 *   1. CLEAN_LDS_WG workgroups of 256 threads in WGP mode, each with 64
 *      KiB of LDS (the most one may have) and 256 VGPRs, so two at a time
 *      fill a WGP's 128 KiB and its four SIMDs' VGPRs; each zeroes its LDS,
 *      its VGPRs and its SGPRs.
 *   2. CLEAN_SGPR_WG workgroups of 1024 threads with 8 VGPRs, each wave
 *      zeroing s0..s105, so every wave slot's SGPRs are reached.
 *
 * The fence after them is an end-of-pipe RELEASE_MEM (rdna2_hq.c hq_put):
 * when it lands, the waves are done. Whether this covers every physical
 * register and every byte of LDS is si_leftover's to show (the cleaner on,
 * and RDNA2_INJECT_NO_CLEAN as its control).
 */
#include "rdna2.h"
#include "rdna2_gc.h"
#include "rdna2_clean_gfx1036.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define CLEAN_CODE_GART		0x00620000ull	/* two pages, 256-byte aligned */
#define CLEAN_SGPR_OFF		0x1000u
#define CLEAN_LDS_WG		8
#define CLEAN_SGPR_WG		16
#define CLEAN_MS		100

CTASSERT(sizeof(clean_vgpr_lds) <= CLEAN_SGPR_OFF);
CTASSERT(sizeof(clean_sgpr) <= PAGE_SIZE);

/* gc_10_3_0_offset.h, segment 0. */
#define COMPUTE_START_X		0x1ba4
#define COMPUTE_PGM_LO		0x1bac
#define COMPUTE_PGM_RSRC1	0x1bb2
#define COMPUTE_RESOURCE_LIMITS	0x1bb5
#define COMPUTE_STATIC_THREAD_MGMT_SE0 0x1bb6
#define COMPUTE_TMPRING_SIZE	0x1bb8
#define COMPUTE_PGM_RSRC3	0x1bc8
/* RSRC1: VGPRS (8-register granules), FLOAT_MODE 0xc0, WGP_MODE, MEM_ORDERED. */
#define CLEAN_RSRC1(granules, wgp) \
	(((granules) - 1u) | (0xc0u << 12) | ((uint32_t)(wgp) << 29) | \
	 0x40000000u)
/* RSRC2: no user SGPRs, TIDIG X only; LDS_SIZE in 512-byte units. */
#define CLEAN_RSRC2(lds)	(((lds) / 512u) << 15)
/* COMPUTE_DISPATCH_INITIATOR: SHADER_EN, FORCE_START_AT_000, ORDER_MODE,
 * CS_W32_EN. */
#define CLEAN_INITIATOR		(0x1u | 0x4u | 0x40u | 0x8000u)

static u_int
clean_sh(struct rdna2_softc *sc, uint32_t *p, uint32_t reg, const uint32_t *v,
    u_int n)
{
	u_int i;

	p[0] = PACKET3(PACKET3_SET_SH_REG, n);
	p[1] = sc->ip.gc.base[0] + reg - SET_SH_REG_START;
	for (i = 0; i < n; i++)
		p[2 + i] = v[i];
	return (2 + n);
}

static u_int
clean_dispatch(struct rdna2_softc *sc, uint32_t *p, uint64_t code,
    uint32_t rsrc1, uint32_t rsrc2, uint32_t threads, uint32_t groups)
{
	const uint32_t pgm[2] = { (uint32_t)(code >> 8),
	    (uint32_t)(code >> 40) };
	const uint32_t rsrc[2] = { rsrc1, rsrc2 };
	const uint32_t zero1[1] = { 0 }, all2[2] = { ~0u, ~0u };
	const uint32_t start[6] = { 0, 0, 0, threads, 1, 1 };
	u_int n = 0;

	n += clean_sh(sc, p + n, COMPUTE_PGM_LO, pgm, 2);
	n += clean_sh(sc, p + n, COMPUTE_PGM_RSRC1, rsrc, 2);
	n += clean_sh(sc, p + n, COMPUTE_PGM_RSRC3, zero1, 1);
	n += clean_sh(sc, p + n, COMPUTE_RESOURCE_LIMITS, zero1, 1);
	n += clean_sh(sc, p + n, COMPUTE_STATIC_THREAD_MGMT_SE0, all2, 2);
	n += clean_sh(sc, p + n, COMPUTE_TMPRING_SIZE, zero1, 1);
	n += clean_sh(sc, p + n, COMPUTE_START_X, start, 6);
	p[n++] = PACKET3(PACKET3_DISPATCH_DIRECT, 3) | PACKET3_SHADER_COMPUTE;
	p[n++] = groups;
	p[n++] = 1;
	p[n++] = 1;
	p[n++] = CLEAN_INITIATOR;
	return (n);
}

/* The code pages, made and mapped on first use, kept until detach. */
static int
clean_code(struct rdna2_softc *sc)
{
	int err, i;

	if (sc->clean_page[0] != NULL)
		return (0);
	for (i = 0; i < 2; i++) {
		sc->clean_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		if ((err = rdna2_gart_map(sc, CLEAN_CODE_GART + i * PAGE_SIZE,
		    vtophys(sc->clean_page[i]))) != 0)
			return (err);
	}
	memcpy(sc->clean_page[0], clean_vgpr_lds, sizeof(clean_vgpr_lds));
	memcpy(sc->clean_page[1], clean_sgpr, sizeof(clean_sgpr));
	wmb();
	return (0);
}

/*
 * Clean the shader cores from queue `q` (VMID 0) and wait for it. 0 when
 * it ran, or when RDNA2_INJECT_NO_CLEAN (the control) skips it; an error
 * when it did not land: the caller must not hand the queue over.
 */
int
rdna2_clean_run(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t ib[2 * 32], seq;
	u_int n = 0;
	int err;

	if ((sc->inject & RDNA2_INJECT_NO_CLEAN) != 0)
		return (0);
	if ((err = clean_code(sc)) != 0)
		return (err);
	n += clean_dispatch(sc, ib + n, CLEAN_CODE_GART, CLEAN_RSRC1(32, 1),
	    CLEAN_RSRC2(65536), 256, CLEAN_LDS_WG);
	n += clean_dispatch(sc, ib + n, CLEAN_CODE_GART + CLEAN_SGPR_OFF,
	    CLEAN_RSRC1(1, 0), CLEAN_RSRC2(0), 1024, CLEAN_SGPR_WG);
	KASSERT(n <= nitems(ib), ("rdna2_clean_run: %u dwords", n));
	if ((err = rdna2_hq_submit(sc, q, ib, n, &seq)) != 0 ||
	    (err = rdna2_hq_wait(sc, q, seq, CLEAN_MS)) != 0) {
		device_printf(sc->dev, "clean: the cleaner did not land (%d); "
		    "the queue is not handed over\n", err);
		return (err);
	}
	sc->cleans++;
	return (0);
}

void
rdna2_clean_free(struct rdna2_softc *sc)
{
	int i;

	for (i = 0; i < 2; i++)
		if (sc->clean_page[i] != NULL) {
			contigfree(sc->clean_page[i], PAGE_SIZE, M_DEVBUF);
			sc->clean_page[i] = NULL;
		}
}
