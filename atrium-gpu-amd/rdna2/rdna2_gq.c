/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_gq.c — the graphics queue on the RDNA2 iGPU (stage 9b,
 * docs/spec/atrium-gpu-amd-rdna2.md): ME pipe 0 queue 0, mapped by the
 * KIQ (MEC1 pipe 0 queue 0) from an MQD as gfx_v10_0_gfx_mqd_init builds
 * it (Linux gfx_v10_0.c, MIT), ring, MQD and writeback in GART pages,
 * the write pointer by doorbell (Navi10's GFX_RING0, in the ME's range).
 * Programmed by registers instead, the HQD went active and took the
 * doorbell but the ME sat in a PFP_SYNC_ME with the PFP busy, reading
 * nothing (2026-12-24).
 *
 * Before the ME and PFP start, the RLC gets the clear-state buffer
 * (RLC_CSIB, gfx10_csb.h) and the CP its context count (CP_MAX_CONTEXT):
 * on the R9700 a gfx queue without them sat busy on its first packet, and
 * stage 3 found the legacy ring here idle, programmed without them.
 *
 * The check (kenv hw.atrium_rdna2.gfx=1): the clear-state preamble as
 * gfx_v10_0_cp_gfx_start sends it, a WRITE_DATA, and a RELEASE_MEM fence
 * after a cache flush, on the gfx queue. The CSB page stays mapped and
 * named in RLC_CSIB until detach: the RLC reads it again after a GFX
 * power-up.
 */
#include "rdna2.h"
#include "rdna2_gc.h"
#include "gfx10_csb.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define GQ_GART_BASE		0x00600000ull
enum { GQ_RING, GQ_MQD, GQ_WB, GQ_CSB, GQ_DATA, GQ_NPAGES };
#define GQ_RING_DW		(PAGE_SIZE / 4)
/* In the writeback page. */
#define WB_RPTR			0x000
#define WB_WPTR			0x100		/* 64-bit */
#define WB_FENCE		0x200
/* AMDGPU_NAVI10_DOORBELL_GFX_RING0, a 64-bit doorbell: dword 2 * n. */
#define DB_GFX_RING0		(0x08b * 2)
/* GC 10.3: gfx_v10_0_gpu_early_init's max_hw_contexts. */
#define GFX10_MAX_HW_CONTEXTS	8
#define GQ_DATA_SEQ		0x6f600d01
#define GQ_FENCE_SEQ		0x00000051

CTASSERT(sizeof(gfx10_csb) <= PAGE_SIZE);

static void	*gq_page[GQ_NPAGES];

static uint64_t
gq_gart(u_int page)
{
	return (GQ_GART_BASE + (uint64_t)page * PAGE_SIZE);
}

/* gfx_v10_0_cp_gfx_enable: the ME, PFP and CE run or halt; CP_STAT idles. */
static int
gq_me_enable(struct rdna2_softc *sc, bool on)
{
	uint32_t v = gc_r(sc, CP_ME_CNTL);
	int us;

	gc_w(sc, CP_ME_CNTL, on ? v & ~CP_ME_HALTS : v | CP_ME_HALTS);
	device_printf(sc->dev, "gq: CP_ME_CNTL %#x -> %#x (read back %#x)\n",
	    v, on ? v & ~CP_ME_HALTS : v | CP_ME_HALTS, gc_r(sc, CP_ME_CNTL));
	for (us = 0; us < 100000; us++) {
		if (gc_r(sc, CP_STAT) == 0)
			return (0);
		DELAY(1);
	}
	return (ETIMEDOUT);
}

static void
gq_report(struct rdna2_softc *sc, const char *when)
{
	volatile uint32_t *wb = gq_page[GQ_WB];

	grbm_select(sc, 0, 0, 0, 0);
	device_printf(sc->dev, "gq %s: CP_ME_CNTL %#x CP_STAT %#x "
	    "CP_BUSY_STAT %#x CP_STALLED_STAT1 %#x GRBM_STATUS %#x ME header "
	    "%#x PFP header %#x\n", when, gc_r(sc, CP_ME_CNTL),
	    gc_r(sc, CP_STAT), gc_r(sc, CP_BUSY_STAT),
	    gc_r(sc, CP_STALLED_STAT1), gc_r(sc, GRBM_STATUS),
	    gc_r(sc, CP_ME_HEADER_DUMP), gc_r(sc, CP_PFP_HEADER_DUMP));
	device_printf(sc->dev, "gq %s: HQD ACTIVE %#x RPTR %#x WPTR %#x "
	    "CNTL %#x BASE %#x DOORBELL %#x CSMD_RPTR %#x; rptr report %#x, "
	    "fence %#x\n", when, gc_r(sc, CP_GFX_HQD_ACTIVE),
	    gc_r(sc, CP_GFX_HQD_RPTR), gc_r(sc, CP_GFX_HQD_WPTR),
	    gc_r(sc, CP_GFX_HQD_CNTL), gc_r(sc, CP_GFX_HQD_BASE),
	    gc_r(sc, CP_RB_DOORBELL_CONTROL), gc_r(sc, CP_GFX_HQD_CSMD_RPTR),
	    wb != NULL ? wb[WB_RPTR / 4] : 0, wb != NULL ?
	    wb[WB_FENCE / 4] : 0);
}

/* The selected gfx HQD goes inactive, bounded at 100 ms. */
static int
gq_dequeue(struct rdna2_softc *sc)
{
	int us;

	if ((gc_r(sc, CP_GFX_HQD_ACTIVE) & 1) == 0)
		return (0);
	gc_w(sc, CP_GFX_HQD_DEQUEUE_REQUEST, 1);
	for (us = 0; us < 100000; us++) {
		if ((gc_r(sc, CP_GFX_HQD_ACTIVE) & 1) == 0)
			break;
		DELAY(1);
	}
	gc_w(sc, CP_GFX_HQD_DEQUEUE_REQUEST, 0);
	return (us == 100000 ? ETIMEDOUT : 0);
}

/* struct v10_gfx_mqd (v10_structs.h), dword offsets. */
#define MQD_BASE_ADDR		128
#define MQD_BASE_ADDR_HI	129
#define MQD_HQD_ACTIVE		130
#define MQD_HQD_VMID		131
#define MQD_HQD_QUEUE_PRIORITY	134
#define MQD_HQD_QUANTUM		135
#define MQD_HQD_BASE		136
#define MQD_HQD_BASE_HI		137
#define MQD_HQD_RPTR		138
#define MQD_HQD_RPTR_ADDR	139
#define MQD_HQD_RPTR_ADDR_HI	140
#define MQD_WPTR_POLL_ADDR_LO	141
#define MQD_WPTR_POLL_ADDR_HI	142
#define MQD_DOORBELL_CONTROL	143
#define MQD_HQD_CNTL		145
#define MQD_HQD_WPTR		149
#define MQD_HQD_WPTR_HI		150
#define MQD_GFX_MQD_CONTROL	162
#define MQD_DWORDS		512
CTASSERT(MQD_DWORDS * 4 <= PAGE_SIZE);

#define PACKET3_MAP_QUEUES	0xa2
static struct rdna2_hq gq_kiq;

/*
 * gfx_v10_0_gfx_mqd_init: the MQD the KIQ loads into ME pipe 0 queue 0,
 * with the HQD's reset values where amdgpu reads them; hq_mtx held.
 */
static void
gq_mqd_init(struct rdna2_softc *sc)
{
	uint32_t *m = gq_page[GQ_MQD];
	uint64_t ring = gq_gart(GQ_RING), wb = gq_gart(GQ_WB);
	uint64_t mqd = gq_gart(GQ_MQD);
	uint32_t v;

	grbm_select(sc, 0, 0, 0, 0);
	memset(m, 0, MQD_DWORDS * 4);
	m[MQD_HQD_WPTR] = 0;
	m[MQD_HQD_WPTR_HI] = 0;
	m[MQD_BASE_ADDR] = (uint32_t)mqd & 0xfffffffc;
	m[MQD_BASE_ADDR_HI] = (uint32_t)(mqd >> 32);
	/* VMID 0, PRIV_STATE, CACHE_POLICY 0. */
	v = gc_r(sc, CP_GFX_MQD_CONTROL) & ~(0xfu | 0x03000000u);
	m[MQD_GFX_MQD_CONTROL] = v | 0x100u;
	m[MQD_HQD_VMID] = 0;
	m[MQD_HQD_QUEUE_PRIORITY] = gc_r(sc, CP_GFX_HQD_QUEUE_PRIORITY) &
	    ~0xfu;
	m[MQD_HQD_QUANTUM] = gc_r(sc, CP_GFX_HQD_QUANTUM) | 1u;
	m[MQD_HQD_BASE] = (uint32_t)(ring >> 8);
	m[MQD_HQD_BASE_HI] = (uint32_t)(ring >> 40);
	m[MQD_HQD_RPTR_ADDR] = (uint32_t)(wb + WB_RPTR) & 0xfffffffc;
	m[MQD_HQD_RPTR_ADDR_HI] = (uint32_t)(wb >> 32) & 0xffff;
	m[MQD_WPTR_POLL_ADDR_LO] = (uint32_t)(wb + WB_WPTR) & 0xfffffffc;
	m[MQD_WPTR_POLL_ADDR_HI] = (uint32_t)(wb >> 32) & 0xffff;
	/* RB_BUFSZ = log2(dwords) - 1, RB_BLKSZ = RB_BUFSZ - 2. */
	v = gc_r(sc, CP_GFX_HQD_CNTL) & ~(0x3fu | 0x3f00u);
	v |= (uint32_t)(ffs(GQ_RING_DW) - 2);
	v |= (uint32_t)(ffs(GQ_RING_DW) - 4) << 8;
	m[MQD_HQD_CNTL] = v;
	v = gc_r(sc, CP_RB_DOORBELL_CONTROL) & ~(0x0ffffffcu | RB_DOORBELL_EN);
	m[MQD_DOORBELL_CONTROL] = v | RB_DOORBELL_OFFSET(DB_GFX_RING0) |
	    RB_DOORBELL_EN;
	m[MQD_HQD_RPTR] = gc_r(sc, CP_GFX_HQD_RPTR);
	m[MQD_HQD_ACTIVE] = 1;
	/* gfx_v10_0_cp_gfx_set_doorbell, Sienna Cichlid's fields. */
	gc_w(sc, CP_RB_DOORBELL_RANGE_LOWER, (DB_GFX_RING0 << 2) & 0xffc);
	gc_w(sc, CP_RB_DOORBELL_RANGE_UPPER, 0xffc);
	wmb();
}

/* gfx10_kiq_map_queues for the gfx ring: ME 0 pipe 0 queue 0, engine 4. */
static int
gq_map(struct rdna2_softc *sc)
{
	uint64_t mqd = gq_gart(GQ_MQD), wptr = gq_gart(GQ_WB) + WB_WPTR;
	uint32_t p[7], seq;
	int err;

	p[0] = PACKET3(PACKET3_MAP_QUEUES, 5);
	p[1] = (0u << 4) | (0u << 8) | (0u << 13) | (0u << 16) |
	    (1u << 18) |	/* ME: 1 is the gfx ME (amdgpu: me == 1 ? 0 : 1) */
	    (0u << 21) | (0u << 24) | (4u << 26) | (1u << 29);
	p[2] = (uint32_t)DB_GFX_RING0 << 2;
	p[3] = (uint32_t)mqd;
	p[4] = (uint32_t)(mqd >> 32);
	p[5] = (uint32_t)wptr;
	p[6] = (uint32_t)(wptr >> 32);
	if ((err = rdna2_hq_submit(sc, &gq_kiq, p, nitems(p), &seq)) != 0)
		return (err);
	if ((err = rdna2_hq_wait(sc, &gq_kiq, seq, 1000)) != 0) {
		rdna2_hq_report(sc, &gq_kiq, "MAP_QUEUES fence missing");
		return (err);
	}
	return (0);
}

static int
gq_alloc(struct rdna2_softc *sc)
{
	u_int i;
	int err;

	for (i = 0; i < GQ_NPAGES; i++) {
		if (gq_page[i] != NULL) {
			memset(gq_page[i], 0, PAGE_SIZE);
			continue;
		}
		gq_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		if ((err = rdna2_gart_map(sc, gq_gart(i),
		    vtophys(gq_page[i]))) != 0)
			return (err);
	}
	memcpy(gq_page[GQ_CSB], gfx10_csb, sizeof(gfx10_csb));
	wmb();
	return (rdna2_gart_flush(sc));
}

/*
 * The CP's graphics side starts: CSIB and the context count, then the ME,
 * PFP and CE run (gfx_v10_0_rlc_resume's init_csb, _cp_gfx_start).
 */
static int
gq_start(struct rdna2_softc *sc)
{
	uint64_t csb = gq_gart(GQ_CSB);
	int err;

	gc1_w(sc, RLC_CSIB_ADDR_HI, (uint32_t)(csb >> 32));
	gc1_w(sc, RLC_CSIB_ADDR_LO, (uint32_t)csb & 0xfffffffc);
	gc1_w(sc, RLC_CSIB_LENGTH, (uint32_t)nitems(gfx10_csb));
	gc_w(sc, CP_MAX_CONTEXT, GFX10_MAX_HW_CONTEXTS - 1);
	gc_w(sc, CP_DEVICE_ID, 1);
	/* gfx_v10_0_constants_init: a GRBM read with no answer times out. */
	gc_w(sc, GRBM_CNTL, (gc_r(sc, GRBM_CNTL) & ~0xffu) | 0xff);
	if ((err = rdna2_hq_create_kiq(sc, &gq_kiq)) != 0) {
		device_printf(sc->dev, "gq: KIQ: %d\n", err);
		return (err);
	}
	mtx_lock(&sc->hq_mtx);
	gq_mqd_init(sc);
	mtx_unlock(&sc->hq_mtx);
	if ((err = gq_map(sc)) != 0) {
		gq_report(sc, "map");
		return (err);
	}
	gq_report(sc, "mapped");
	if ((err = gq_me_enable(sc, true)) != 0)
		device_printf(sc->dev, "gq: CP_STAT not idle after the ME "
		    "started (%#x)\n", gc_r(sc, CP_STAT));
	return (0);
}

static void
gq_kick(struct rdna2_softc *sc, uint32_t wptr)
{
	volatile uint32_t *wb = gq_page[GQ_WB];

	wmb();
	wb[WB_WPTR / 4 + 1] = 0;
	wb[WB_WPTR / 4] = wptr;
	wmb();
	if (sc->doorbell != NULL)
		bus_write_8(sc->doorbell, (bus_size_t)DB_GFX_RING0 * 4, wptr);
	else {
		mtx_lock(&sc->hq_mtx);
		grbm_select(sc, 0, 0, 0, 0);
		gc_w(sc, CP_GFX_HQD_WPTR, wptr);
		gc_w(sc, CP_GFX_HQD_WPTR_HI, 0);
		mtx_unlock(&sc->hq_mtx);
	}
}

int
rdna2_gq_test(struct rdna2_softc *sc, int level)
{
	volatile uint32_t *data, *wb;
	uint32_t *ring;
	uint64_t fence;
	u_int w = 0, i;
	int err, ms;

	if (!sc->gmc_on || sc->ip.gc.nbase < 2 || level < 1)
		return (ENXIO);
	if ((err = gq_alloc(sc)) != 0)
		return (err);
	ring = gq_page[GQ_RING];
	data = gq_page[GQ_DATA];
	wb = gq_page[GQ_WB];
	data[0] = 0xffffffff;
	fence = gq_gart(GQ_WB) + WB_FENCE;
	gq_report(sc, "before");
	sc->gq_on = true;		/* rdna2_gq_stop undoes a partial start */
	if ((err = gq_start(sc)) != 0)
		return (err);

	/* gfx_v10_0_cp_gfx_start's ring preamble: the CSB, then SET_BASE. */
	for (i = 0; i < nitems(gfx10_csb); i++)
		ring[w++] = gfx10_csb[i];
	ring[w++] = PACKET3(PACKET3_SET_BASE, 2);
	ring[w++] = CE_PARTITION_BASE;
	ring[w++] = 0x8000;
	ring[w++] = 0x8000;
	ring[w++] = PACKET3(PACKET3_WRITE_DATA, 3);
	ring[w++] = WRITE_DATA_DST_MEM | WR_CONFIRM;
	ring[w++] = (uint32_t)gq_gart(GQ_DATA);
	ring[w++] = (uint32_t)(gq_gart(GQ_DATA) >> 32);
	ring[w++] = GQ_DATA_SEQ;
	/* gfx_v10_0_ring_emit_fence, gfx: the same RELEASE_MEM. */
	ring[w++] = PACKET3(PACKET3_RELEASE_MEM, 6);
	ring[w++] = RELEASE_MEM_GCR | CACHE_FLUSH_AND_INV_TS_EVENT | (5u << 8);
	ring[w++] = RELEASE_MEM_DATA32;
	ring[w++] = (uint32_t)fence;
	ring[w++] = (uint32_t)(fence >> 32);
	ring[w++] = GQ_FENCE_SEQ;
	ring[w++] = 0;
	ring[w++] = 0;
	KASSERT(w < GQ_RING_DW, ("gq ring overflow"));
	gq_kick(sc, w);
	for (ms = 0; ms < 1000 && wb[WB_FENCE / 4] != GQ_FENCE_SEQ; ms++)
		DELAY(1000);
	(void)rdna2_ih_drain(sc, "gq");
	device_printf(sc->dev, "gq: %u dwords on ME pipe 0 queue 0 (%s): "
	    "WRITE_DATA %s (%#x), fence %s in %d ms, rptr report %u\n", w,
	    sc->doorbell != NULL ? "doorbell" : "wptr register",
	    data[0] == GQ_DATA_SEQ ? "landed" : "MISSING", data[0],
	    wb[WB_FENCE / 4] == GQ_FENCE_SEQ ? "landed" : "MISSING", ms,
	    wb[WB_RPTR / 4]);
	if (data[0] != GQ_DATA_SEQ || wb[WB_FENCE / 4] != GQ_FENCE_SEQ) {
		gq_report(sc, "after");
		return (EIO);
	}
	return (0);
}

/* Before the hubs go: the HQD dequeued, the ME halted. */
void
rdna2_gq_stop(struct rdna2_softc *sc)
{
	int err;

	if (!sc->gq_on)
		return;
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, 0, 0, 0, 0);
	err = gq_dequeue(sc);
	mtx_unlock(&sc->hq_mtx);
	if (err != 0)
		device_printf(sc->dev, "gq: HQD would not dequeue at stop\n");
	(void)gq_me_enable(sc, false);
	rdna2_hq_stop(sc, &gq_kiq);
	sc->gq_on = false;
}

/* After bus mastering is off. */
void
rdna2_gq_free(struct rdna2_softc *sc)
{
	u_int i;

	(void)sc;
	rdna2_hq_free(&gq_kiq);
	for (i = 0; i < GQ_NPAGES; i++) {
		if (gq_page[i] != NULL)
			contigfree(gq_page[i], PAGE_SIZE, M_DEVBUF);
		gq_page[i] = NULL;
	}
}
