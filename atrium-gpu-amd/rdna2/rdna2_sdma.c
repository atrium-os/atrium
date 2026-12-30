/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_sdma.c — stage 7: SDMA0 (5.2.6), the iGPU's copy and fill engine
 * (docs/spec/atrium-gpu-amd-rdna2.md). Its firmware comes in with the RLC
 * autoload (stage 1, PSP LOAD_IP_FW); here the engine is un-halted and its
 * gfx ring set up by registers the way amdgpu's sdma_v5_2_gfx_resume_instance
 * does on bare metal (sdma_v5_2.c, MIT), in GART pages under VMID 0, with
 * the write pointer in a register (no doorbell) and the read pointer
 * written back to memory.
 *
 * The check (kenv hw.atrium_rdna2.sdma=1, with psp=4 gmc=1) runs, in one
 * submission: CONSTANT_FILL over a buffer, COPY_LINEAR of a patterned
 * buffer (both larger than a page, across GART pages that are not
 * physically contiguous in order), a FENCE to memory and a TRAP. It
 * passes when every byte is right, the fence holds its sequence number,
 * the read pointer caught up with the write pointer and IH carried the
 * SDMA0 trap. It does that SDMA_RUNS times with a new pattern each time,
 * 24 dwords a run, so the write pointer passes the end of the 1024-dword
 * ring and the engine follows it round (the pointers only grow).
 *
 * Offsets are gc_10_3_0_offset.h's (GC segment 0), fields
 * gc_10_3_0_sh_mask.h's, packets navi10_sdma_pkt_open.h's (all MIT).
 */
#include "rdna2.h"

#include <sys/sx.h>
#include "rdna2_gc.h"

#include <vm/vm.h>
#include <vm/pmap.h>

/* SDMA0 registers, GC segment 0 (dwords). */
#define SDMA0_CNTL			0x001c
#define SDMA0_SEM_WAIT_FAIL_TIMER_CNTL	0x0021
#define SDMA0_STATUS_REG		0x0025
#define SDMA0_STATUS1_REG		0x0026
#define SDMA0_F32_CNTL			0x002a
#define SDMA0_FREEZE			0x002b
#define FREEZE_FREEZE			(1u << 4)
#define FREEZE_FROZEN			(1u << 5)
#define GRBM_SOFT_RESET			0x0da8
#define GRBM_SOFT_RESET_SDMA0		(1u << 23)
#define SDMA0_UTCL1_CNTL		0x003c
#define SDMA0_UTCL1_PAGE		0x0048
#define SDMA0_GFX_RB_CNTL		0x0080
#define SDMA0_GFX_RB_BASE		0x0081
#define SDMA0_GFX_RB_BASE_HI		0x0082
#define SDMA0_GFX_RB_RPTR		0x0083
#define SDMA0_GFX_RB_RPTR_HI		0x0084
#define SDMA0_GFX_RB_WPTR		0x0085
#define SDMA0_GFX_RB_WPTR_HI		0x0086
#define SDMA0_GFX_RB_WPTR_POLL_CNTL	0x0087
#define SDMA0_GFX_RB_RPTR_ADDR_HI	0x0088
#define SDMA0_GFX_RB_RPTR_ADDR_LO	0x0089
#define SDMA0_GFX_IB_CNTL		0x008a
#define SDMA0_GFX_DOORBELL		0x0092
#define SDMA0_GFX_RB_WPTR_POLL_ADDR_HI	0x00b2
#define SDMA0_GFX_RB_WPTR_POLL_ADDR_LO	0x00b3
#define SDMA0_GFX_MINOR_PTR_UPDATE	0x00b5

/* Fields. */
#define CNTL_TRAP_ENABLE		(1u << 0)
#define CNTL_UTC_L1_ENABLE		(1u << 1)
#define CNTL_MIDCMD_PREEMPT_ENABLE	(1u << 5)
#define CNTL_AUTO_CTXSW_ENABLE		(1u << 18)
#define F32_CNTL_HALT			(1u << 0)
#define RB_CNTL_RB_ENABLE		(1u << 0)
#define RB_CNTL_RB_SIZE_SHIFT		1	/* log2 dwords */
#define RB_CNTL_RB_SIZE_MASK		0x3eu
#define RB_CNTL_RPTR_WRITEBACK_ENABLE	(1u << 12)
#define RB_CNTL_RB_VMID_MASK		0x0f000000u
#define IB_CNTL_IB_ENABLE		(1u << 0)
#define WPTR_POLL_F32_POLL_ENABLE	(1u << 2)
#define DOORBELL_ENABLE			(1u << 28)
#define UTCL1_CNTL_REDO_DELAY_SHIFT	1
#define UTCL1_CNTL_REDO_DELAY_MASK	(0x1fu << 1)
#define UTCL1_CNTL_RESP_MODE_SHIFT	9
#define UTCL1_CNTL_RESP_MODE_MASK	(0x3u << 9)
#define UTCL1_PAGE_LLC_NOALLOC		(1u << 24)
#define CACHE_POLICY_L2_DEFAULT		0u	/* CACHE_{READ,WRITE}_POLICY_L2__DEFAULT */
#define STATUS_IDLE			(1u << 0)

/* Packets. */
#define SDMA_OP_NOP			0
#define SDMA_OP_COPY			1
#define SDMA_OP_INDIRECT		4
#define SDMA_OP_POLL_REGMEM		8
#define SDMA_POLL_MEM_EQUAL		((3u << 28) | (1u << 31))
#define SDMA_POLL_FOREVER		((0xfffu << 16) | 10u)
#define WB_NEVER			0x100		/* stays 0 */
#define SDMA_INDIRECT_VMID(v)		(((uint32_t)(v) & 0xf) << 16)
#define SDMA_OP_FENCE			5
#define SDMA_OP_TRAP			6
#define SDMA_OP_CONST_FILL		11
#define SDMA_OP_GCR_REQ			17
/*
 * sdma_v5_2_ring_emit_mem_sync's GCR control (SDMA_GCR_*, the same bits as
 * ACQUIRE_MEM's): GLI, GLK, GLV and GL1 invalidated, GLM invalidated, GL2
 * written back and invalidated. SDMA_GCR_WB: GLM and GL2 written back.
 */
#define SDMA_GCR_ALL	((1u << 0) | (1u << 5) | (1u << 7) | (1u << 8) | \
			    (1u << 9) | (1u << 14) | (1u << 15))
#define SDMA_GCR_WB	((1u << 4) | (1u << 15))
#define SDMA_SUBOP_COPY_LINEAR		0
#define SDMA_HDR(op, sub)		((uint32_t)(op) | ((uint32_t)(sub) << 8))
#define SDMA_FENCE_MTYPE_UC		(3u << 16)
#define SDMA_FILL_DWORD			(2u << 30)	/* FILLSIZE: dwords */

/* IH: SOC15_IH_CLIENTID_SDMA0, SDMA0_5_0__SRCID__SDMA_TRAP. */
#define IH_CLIENT_SDMA0			0x08
#define IH_SRC_SDMA_TRAP		0xe0

/* GART layout (VMID 0), past the queue slots (rdna2_hq.c ends at 4 MiB). */
#define SDMA_RING_GART			0x00800000ull	/* 1 page, 1024 dwords */
#define SDMA_WB_GART			0x00801000ull	/* rptr wb, wptr poll, fence */
#define SDMA_SRC_GART			0x00810000ull
#define SDMA_DST_GART			0x00820000ull
#define SDMA_FILL_GART			0x00830000ull
#define SDMA_BUF_PAGES			16		/* per buffer: 64 KiB */
#define SDMA_BUF_BYTES			(SDMA_BUF_PAGES * PAGE_SIZE)
#define SDMA_RING_DW			(PAGE_SIZE / 4)
#define WB_RPTR				0x000		/* bytes in the wb page */
#define WB_WPTR_POLL			0x040
#define WB_FENCE			0x080
#define FILL_VALUE			0x5dafa11eu
#define FENCE_SEQ0			0x7ac00001u
#define SDMA_RUNS			64

/*
 * The engine's pages: ring, wb, then each buffer's pages. Each buffer is
 * SDMA_BUF_PAGES separate pages mapped in REVERSE order, so a copy that
 * crossed pages by physical address instead of by GART would show.
 */
#define SDMA_NPAGES			(2 + 3 * SDMA_BUF_PAGES)
static void	*sdma_page[SDMA_NPAGES];
static bool	 sdma_on;
static uint32_t	 sdma_wptr;			/* dwords written */
static uint32_t	 sdma_seq;

static inline uint32_t *
buf_page(u_int buf, u_int i)
{
	return (sdma_page[2 + buf * SDMA_BUF_PAGES + i]);
}

/* The ring and writeback pages, made and mapped once until detach. */
static int
sdma_ring_pages(struct rdna2_softc *sc)
{
	u_int i;
	int err;

	for (i = 0; i < 2; i++) {
		if (sdma_page[i] != NULL)
			continue;
		sdma_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	}
	if ((err = rdna2_gart_map(sc, SDMA_RING_GART,
	    vtophys(sdma_page[0]))) != 0 ||
	    (err = rdna2_gart_map(sc, SDMA_WB_GART,
	    vtophys(sdma_page[1]))) != 0)
		return (err);
	return (rdna2_gart_flush(sc));
}

/* The ring pages plus the check's three buffers. */
static int
sdma_pages(struct rdna2_softc *sc)
{
	static const uint64_t base[3] = { SDMA_SRC_GART, SDMA_DST_GART,
	    SDMA_FILL_GART };
	u_int b, i;
	int err;

	for (i = 2; i < SDMA_NPAGES; i++) {
		if (sdma_page[i] != NULL)
			continue;
		sdma_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	}
	if ((err = sdma_ring_pages(sc)) != 0)
		return (err);
	for (b = 0; b < 3; b++)
		for (i = 0; i < SDMA_BUF_PAGES; i++) {
			err = rdna2_gart_map(sc, base[b] + (uint64_t)i *
			    PAGE_SIZE, vtophys(buf_page(b,
			    SDMA_BUF_PAGES - 1 - i)));
			if (err != 0)
				return (err);
		}
	return (rdna2_gart_flush(sc));
}

/* GART byte `off` of buffer `b`, through the reversed page order. */
static inline uint32_t *
buf_word(u_int b, u_int off)
{
	return (buf_page(b, SDMA_BUF_PAGES - 1 - off / PAGE_SIZE) +
	    (off % PAGE_SIZE) / 4);
}

static void
sdma_report(struct rdna2_softc *sc, const char *when)
{
	device_printf(sc->dev, "sdma: %s: F32_CNTL %#x CNTL %#x STATUS %#x "
	    "RB_CNTL %#x rptr %#x wptr %#x IB_CNTL %#x\n", when,
	    gc_r(sc, SDMA0_F32_CNTL), gc_r(sc, SDMA0_CNTL),
	    gc_r(sc, SDMA0_STATUS_REG), gc_r(sc, SDMA0_GFX_RB_CNTL),
	    gc_r(sc, SDMA0_GFX_RB_RPTR), gc_r(sc, SDMA0_GFX_RB_WPTR),
	    gc_r(sc, SDMA0_GFX_IB_CNTL));
}

/*
 * sdma_v5_2_start on bare metal with PSP-loaded firmware: un-halt, enable
 * context switching, then the gfx ring (sdma_v5_2_gfx_resume_instance).
 */
static void
sdma_start(struct rdna2_softc *sc)
{
	uint32_t *wb = sdma_page[1];
	uint32_t rb, v;
	uint64_t a;

	gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) & ~F32_CNTL_HALT);
	gc_w(sc, SDMA0_CNTL, gc_r(sc, SDMA0_CNTL) | CNTL_AUTO_CTXSW_ENABLE);

	gc_w(sc, SDMA0_SEM_WAIT_FAIL_TIMER_CNTL, 0);
	rb = gc_r(sc, SDMA0_GFX_RB_CNTL);
	rb &= ~(RB_CNTL_RB_ENABLE | RB_CNTL_RB_SIZE_MASK |
	    RB_CNTL_RB_VMID_MASK);
	rb |= (uint32_t)(ffs(SDMA_RING_DW) - 1) << RB_CNTL_RB_SIZE_SHIFT;
	gc_w(sc, SDMA0_GFX_RB_CNTL, rb);
	gc_w(sc, SDMA0_GFX_RB_RPTR, 0);
	gc_w(sc, SDMA0_GFX_RB_RPTR_HI, 0);
	gc_w(sc, SDMA0_GFX_RB_WPTR, 0);
	gc_w(sc, SDMA0_GFX_RB_WPTR_HI, 0);

	a = SDMA_WB_GART + WB_WPTR_POLL;
	gc_w(sc, SDMA0_GFX_RB_WPTR_POLL_ADDR_LO, (uint32_t)a);
	gc_w(sc, SDMA0_GFX_RB_WPTR_POLL_ADDR_HI, (uint32_t)(a >> 32));
	gc_w(sc, SDMA0_GFX_RB_WPTR_POLL_CNTL,
	    gc_r(sc, SDMA0_GFX_RB_WPTR_POLL_CNTL) | WPTR_POLL_F32_POLL_ENABLE);
	a = SDMA_WB_GART + WB_RPTR;
	gc_w(sc, SDMA0_GFX_RB_RPTR_ADDR_HI, (uint32_t)(a >> 32));
	gc_w(sc, SDMA0_GFX_RB_RPTR_ADDR_LO, (uint32_t)a & ~3u);
	rb |= RB_CNTL_RPTR_WRITEBACK_ENABLE;
	gc_w(sc, SDMA0_GFX_RB_BASE, (uint32_t)(SDMA_RING_GART >> 8));
	gc_w(sc, SDMA0_GFX_RB_BASE_HI, (uint32_t)(SDMA_RING_GART >> 40));

	sdma_wptr = 0;
	wb[WB_RPTR / 4] = 0;
	wb[WB_RPTR / 4 + 1] = 0;
	wb[WB_WPTR_POLL / 4] = 0;
	wb[WB_WPTR_POLL / 4 + 1] = 0;
	gc_w(sc, SDMA0_GFX_MINOR_PTR_UPDATE, 1);
	gc_w(sc, SDMA0_GFX_RB_WPTR, 0);
	gc_w(sc, SDMA0_GFX_RB_WPTR_HI, 0);
	gc_w(sc, SDMA0_GFX_DOORBELL,
	    gc_r(sc, SDMA0_GFX_DOORBELL) & ~DOORBELL_ENABLE);
	gc_w(sc, SDMA0_GFX_MINOR_PTR_UPDATE, 0);

	v = gc_r(sc, SDMA0_CNTL) | CNTL_UTC_L1_ENABLE |
	    CNTL_MIDCMD_PREEMPT_ENABLE | CNTL_TRAP_ENABLE;
	gc_w(sc, SDMA0_CNTL, v);
	v = gc_r(sc, SDMA0_UTCL1_CNTL);
	v = (v & ~UTCL1_CNTL_RESP_MODE_MASK) | (3u << UTCL1_CNTL_RESP_MODE_SHIFT);
	v = (v & ~UTCL1_CNTL_REDO_DELAY_MASK) |
	    (9u << UTCL1_CNTL_REDO_DELAY_SHIFT);
	gc_w(sc, SDMA0_UTCL1_CNTL, v);
	v = gc_r(sc, SDMA0_UTCL1_PAGE) & 0xff0fffu;
	v |= (CACHE_POLICY_L2_DEFAULT << 12) | (CACHE_POLICY_L2_DEFAULT << 14) |
	    UTCL1_PAGE_LLC_NOALLOC;
	gc_w(sc, SDMA0_UTCL1_PAGE, v);
	gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) & ~F32_CNTL_HALT);

	gc_w(sc, SDMA0_GFX_RB_CNTL, rb | RB_CNTL_RB_ENABLE);
	gc_w(sc, SDMA0_GFX_IB_CNTL,
	    gc_r(sc, SDMA0_GFX_IB_CNTL) | IB_CNTL_IB_ENABLE);
	sdma_on = true;
}

static void
ring_put(uint32_t v)
{
	uint32_t *ring = sdma_page[0];

	ring[sdma_wptr % SDMA_RING_DW] = v;
	sdma_wptr++;
}

/*
 * GCR_REQ over all memory (sdma_v5_2_ring_emit_mem_sync's packet: base and
 * limit 0, VMID 0), with control bits `gcr`. The field layout is not yet
 * checked against sdma_v5_2_pkt_open.h (PAYLOAD2: BASE_VA_47_32 in 15:0,
 * GCR_CONTROL_15_0 in 31:16, as review recalls it), so FEAT_CACHE_ISOLATED
 * is not reported while copy queues are on (rdna2_fe_cache_isolated).
 */
static void
emit_gcr(uint32_t gcr)
{
	ring_put(SDMA_HDR(SDMA_OP_GCR_REQ, 0));
	ring_put(0);				/* BASE_VA_31_7 */
	ring_put((gcr & 0xffffu) << 16);	/* GCR_CONTROL_15_0, BASE_VA_47_32 */
	ring_put((gcr >> 16) & 0x7u);		/* GCR_CONTROL_18_16, LIMIT_VA_31_7 */
	ring_put(0);				/* LIMIT_VA_47_32, VMID */
}

/* Pad to 8 dwords with NOPs, then hand the ring to the engine. */
static void
ring_commit(struct rdna2_softc *sc)
{
	uint32_t *wb = sdma_page[1];
	uint64_t b;

	while (sdma_wptr % 8 != 0)
		ring_put(SDMA_HDR(SDMA_OP_NOP, 0));
	wmb();
	/* The pointer registers count bytes, and only grow. */
	b = (uint64_t)sdma_wptr << 2;
	wb[WB_WPTR_POLL / 4] = (uint32_t)b;
	wb[WB_WPTR_POLL / 4 + 1] = (uint32_t)(b >> 32);
	gc_w(sc, SDMA0_GFX_RB_WPTR, (uint32_t)b);
	gc_w(sc, SDMA0_GFX_RB_WPTR_HI, (uint32_t)(b >> 32));
}

static void
emit_fill(uint64_t dst, uint32_t value, uint32_t bytes)
{
	ring_put(SDMA_HDR(SDMA_OP_CONST_FILL, 0) | SDMA_FILL_DWORD);
	ring_put((uint32_t)dst);
	ring_put((uint32_t)(dst >> 32));
	ring_put(value);
	ring_put(bytes - 1);
}

static void
emit_copy(uint64_t dst, uint64_t src, uint32_t bytes)
{
	ring_put(SDMA_HDR(SDMA_OP_COPY, SDMA_SUBOP_COPY_LINEAR));
	ring_put(bytes - 1);
	ring_put(0);				/* no endian swap */
	ring_put((uint32_t)src);
	ring_put((uint32_t)(src >> 32));
	ring_put((uint32_t)dst);
	ring_put((uint32_t)(dst >> 32));
}

static void
emit_fence_trap(uint64_t addr, uint32_t seq)
{
	ring_put(SDMA_HDR(SDMA_OP_FENCE, 0) | SDMA_FENCE_MTYPE_UC);
	ring_put((uint32_t)addr);
	ring_put((uint32_t)(addr >> 32));
	ring_put(seq);
	ring_put(SDMA_HDR(SDMA_OP_TRAP, 0));
	ring_put(0);				/* INT_CONTEXT */
}

/* Wait (at most `ms`) for the fence to hold `seq`; true if it did. */
static bool
fence_wait(struct rdna2_softc *sc, uint32_t seq, u_int ms)
{
	volatile uint32_t *wb = sdma_page[1];
	u_int i;

	for (i = 0; i < ms; i++) {
		if (wb[WB_FENCE / 4] == seq)
			return (true);
		if (!sc->msi)
			(void)rdna2_ih_drain(sc, NULL);
		DELAY(1000);
	}
	return (wb[WB_FENCE / 4] == seq);
}

/* Every word of the fill and the copy. Returns the wrong words. */
static u_int
check_bufs(uint32_t salt, u_int *first)
{
	u_int off, bad = 0;

	*first = ~0u;
	for (off = 0; off < SDMA_BUF_BYTES; off += 4) {
		if (*buf_word(2, off) != FILL_VALUE ||
		    *buf_word(1, off) != (off ^ salt)) {
			if (bad++ == 0)
				*first = off;
		}
	}
	return (bad);
}

static void
pattern(uint32_t salt)
{
	u_int off;

	for (off = 0; off < SDMA_BUF_BYTES; off += 4) {
		*buf_word(0, off) = off ^ salt;
		*buf_word(1, off) = 0xdeadbeef;
		*buf_word(2, off) = 0;
	}
}

int
rdna2_sdma_test(struct rdna2_softc *sc)
{
	volatile uint32_t *wb;
	uint32_t salt;
	u_int run, bad, first, traps0, rptr, good = 0;
	bool ok = true;
	int err;

	if (!sc->gmc_on)
		return (ENXIO);
	if ((err = sdma_pages(sc)) != 0)
		return (err);
	wb = sdma_page[1];
	wb[WB_FENCE / 4] = 0;
	sdma_report(sc, "before");
	if (!sdma_on)
		sdma_start(sc);
	sdma_report(sc, "started");
	for (run = 0; run < SDMA_RUNS; run++) {
		salt = 0x13579bdfu * (run + 1);
		pattern(salt);
		wmb();
		traps0 = sc->ih_sdma_traps;
		sdma_seq = FENCE_SEQ0 + run;
		emit_fill(SDMA_FILL_GART, FILL_VALUE, SDMA_BUF_BYTES);
		emit_copy(SDMA_DST_GART, SDMA_SRC_GART, SDMA_BUF_BYTES);
		emit_fence_trap(SDMA_WB_GART + WB_FENCE, sdma_seq);
		ring_commit(sc);
		if (!fence_wait(sc, sdma_seq, 1000)) {
			sdma_report(sc, "timeout");
			device_printf(sc->dev, "sdma: run %u: fence %#x, want "
			    "%#x; rptr wb %#x\n", run, wb[WB_FENCE / 4],
			    sdma_seq, wb[WB_RPTR / 4]);
			return (ETIMEDOUT);
		}
		/* The trap follows the fence; give IH a moment. */
		DELAY(2000);
		(void)rdna2_ih_drain(sc, NULL);
		rmb();
		bad = check_bufs(salt, &first);
		rptr = wb[WB_RPTR / 4];
		if (bad == 0 && rptr == sdma_wptr << 2 &&
		    sc->ih_sdma_traps != traps0) {
			good++;
			if (run != 0 && run != SDMA_RUNS - 1)
				continue;
		} else
			ok = false;
		device_printf(sc->dev, "sdma: run %u: fill + copy of %u bytes: "
		    "%u words wrong; fence %#x; rptr wb %#x of wptr %#x; "
		    "traps %u\n", run, SDMA_BUF_BYTES, bad,
		    wb[WB_FENCE / 4], rptr, sdma_wptr << 2,
		    sc->ih_sdma_traps - traps0);
		if (bad != 0)
			device_printf(sc->dev, "sdma:   first wrong at %#x: "
			    "fill %#x copy %#x\n", first, *buf_word(2, first),
			    *buf_word(1, first));
	}
	device_printf(sc->dev, "sdma: %u of %u runs right; the ring went round "
	    "%u times\n", good, SDMA_RUNS, sdma_wptr / SDMA_RING_DW);
	sdma_report(sc, "after");
	return (ok ? 0 : EIO);
}

/*
 * --- the engine for client copy queues (rdna2_fe.c) ---
 *
 * One kernel ring (VMID 0) serves every copy queue. A client's work is an
 * INDIRECT_BUFFER packet that runs `dw` dwords at `va` under the client's
 * VMID (sdma_v5_2_ring_emit_ib), then a FENCE to the writeback page with
 * the next sequence number and a TRAP. The IB itself lives in kernel pages
 * mapped read-only into the client's VM (rdna2_fe.c), so the client never
 * writes engine commands.
 */
/* The first copy queue starts the engine; vm_sx serialises the callers. */
int
rdna2_sdma_up(struct rdna2_softc *sc)
{
	int err = 0;

	sx_xlock(&sc->vm_sx);
	if (!sdma_on && (err = sdma_ring_pages(sc)) == 0) {
		mtx_lock(&sc->sdma_mtx);
		sdma_seq = ((uint32_t *)sdma_page[1])[WB_FENCE / 4];
		atomic_store_rel_32(&sc->sdma_seen, sdma_seq);
		sdma_start(sc);
		sdma_report(sc, "started for copy queues");
		mtx_unlock(&sc->sdma_mtx);
	}
	sx_xunlock(&sc->vm_sx);
	return (err);
}

int
rdna2_sdma_submit_ib(struct rdna2_softc *sc, uint64_t va, u_int dw,
    u_int vmid, bool hang, struct rdna2_cq_track *t, uint32_t *seq)
{
	volatile uint32_t *wb = sdma_page[1];
	uint32_t used;

	if ((va & 31) != 0 || dw == 0 || dw > 0xfffff || vmid == 0 ||
	    vmid > 15)
		return (EINVAL);
	mtx_lock(&sc->sdma_mtx);
	if (!sdma_on || sc->sdma_wedged) {
		mtx_unlock(&sc->sdma_mtx);
		return (EIO);
	}
	/* rptr writeback counts bytes (64 bits); what is not read yet. */
	used = sdma_wptr - (uint32_t)((wb[WB_RPTR / 4] |
	    (uint64_t)wb[WB_RPTR / 4 + 1] << 32) >> 2);
	if (used > SDMA_RING_DW || used + 48 > SDMA_RING_DW) {
		mtx_unlock(&sc->sdma_mtx);
		return (EAGAIN);
	}
	if (hang) {		/* RDNA2_INJECT_SDMA_HANG */
		device_printf(sc->dev, "sdma: inject: this copy work waits "
		    "forever\n");
		ring_put(SDMA_HDR(SDMA_OP_POLL_REGMEM, 0) | SDMA_POLL_MEM_EQUAL);
		ring_put((uint32_t)(SDMA_WB_GART + WB_NEVER));
		ring_put((uint32_t)((SDMA_WB_GART + WB_NEVER) >> 32));
		ring_put(RDNA2_INJECT_SDMA_MARK);
		ring_put(0xffffffffu);
		ring_put(SDMA_POLL_FOREVER);
	}
	/*
	 * The client's copies see nothing stale (GL2 is shared by all VMIDs
	 * and physically tagged), and what they write reaches memory before
	 * the fence: GCR_REQs before and after the IB.
	 */
	emit_gcr(SDMA_GCR_ALL);
	/* The IB packet (6 dwords) ends on an 8-dword boundary. */
	while ((sdma_wptr + 6) % 8 != 0)
		ring_put(SDMA_HDR(SDMA_OP_NOP, 0));
	ring_put(SDMA_HDR(SDMA_OP_INDIRECT, 0) | SDMA_INDIRECT_VMID(vmid));
	ring_put((uint32_t)va & ~31u);
	ring_put((uint32_t)(va >> 32));
	ring_put(dw);
	ring_put(0);			/* no CSA: no mid-IB preemption */
	ring_put(0);
	emit_gcr(SDMA_GCR_WB);
	*seq = ++sdma_seq;
	emit_fence_trap(SDMA_WB_GART + WB_FENCE, *seq);
	ring_commit(sc);
	t->last = *seq;		/* under sdma_mtx: a reset sees it */
	t->any = true;
	mtx_unlock(&sc->sdma_mtx);
	return (0);
}

/*
 * From the IH drain, per SDMA trap: the fence it follows has landed. Copy
 * work counts as finished only from here, after the drain has also passed
 * any page fault the work raised (rdna2_fe_cq_done), so a copy that
 * faulted fails rather than retiring on its fence.
 */
void
rdna2_sdma_trap(struct rdna2_softc *sc)
{
	volatile uint32_t *wb = sdma_page[1];

	if (wb != NULL)
		atomic_store_rel_32(&sc->sdma_seen, wb[WB_FENCE / 4]);
}

bool
rdna2_sdma_seen(struct rdna2_softc *sc, uint32_t seq)
{
	return ((int32_t)(atomic_load_acq_32(&sc->sdma_seen) - seq) >= 0);
}

bool
rdna2_sdma_done(uint32_t seq)
{
	volatile uint32_t *wb = sdma_page[1];

	return (wb != NULL && (int32_t)(wb[WB_FENCE / 4] - seq) >= 0);
}

/*
 * The engine stopped moving (a copy queue's work outlived the hang
 * check). Reset SDMA0 alone, as amdgpu_sdma_reset_engine does for
 * sdma_v5_2 (stop_queue, soft_reset_kernel_queue, start_kernel_queue): in
 * RLC safe mode, ring off, FREEZE and wait for FROZEN, halt, UTCL1 off;
 * pulse GRBM_SOFT_RESET.SOFT_RESET_SDMA0; unfreeze; then a fresh ring.
 * The PSP-loaded microcode survives a soft reset (sdma_v5_2_start does
 * one on every start). Every copy queue's work that had not landed fails
 * (its track's dead range); the queues run on. If the engine will not
 * freeze, it is halted instead and copy work fails with EIO until a GPU
 * reset (rdna2_recover.c).
 */
/* What will never land now: each copy queue's (seen, last]. sdma_mtx. */
static void
sdma_void_unlanded(struct rdna2_softc *sc)
{
	struct rdna2_cq_track *t;
	uint32_t seen;
	bool owes;
	u_int i;

	mtx_assert(&sc->sdma_mtx, MA_OWNED);
	seen = atomic_load_acq_32(&sc->sdma_seen);
	for (i = 0; i < nitems(sc->cq_live); i++) {
		t = sc->cq_live[i];
		if (t == NULL)
			continue;
		owes = t->owes;
		t->owes = false;
		if (!t->any || (int32_t)(seen - t->last) >= 0)
			continue;
		/* Only the newest such range: an older one reads failed. */
		t->spare = !owes;
		t->spare_lo = seen + 1;
		t->spare_hi = t->last;
		if (t->spare)
			device_printf(sc->dev, "sdma: uid %d's copies %#x to "
			    "%#x lost to a reset its account did not owe: "
			    "ECANCELED\n", (int)t->blame_uid, t->spare_lo,
			    t->spare_hi);
		/* An earlier range is widened, never dropped: failed, not done. */
		if (!t->dead)
			t->dead_lo = seen + 1;
		t->dead = true;
		t->dead_hi = t->last;
	}
}

int
rdna2_sdma_reset(struct rdna2_softc *sc)
{
	volatile uint32_t *wb = sdma_page[1];
	uint32_t v, frz = 0;
	int us, err;

	(void)rdna2_ih_drain(sc, NULL);	/* traps that landed count */
	mtx_lock(&sc->sdma_mtx);
	if (!sdma_on || sc->sdma_wedged) {
		mtx_unlock(&sc->sdma_mtx);
		return (EIO);
	}
	sdma_report(sc, "hung");
	device_printf(sc->dev, "sdma: fence %#x of %#x, rptr wb %#x of wptr "
	    "%#x; resetting the engine\n", wb[WB_FENCE / 4], sdma_seq,
	    wb[WB_RPTR / 4], sdma_wptr << 2);
	mtx_lock(&sc->hq_mtx);
	err = rdna2_rlc_safe_mode(sc, true);
	gc_w(sc, SDMA0_GFX_RB_CNTL,
	    gc_r(sc, SDMA0_GFX_RB_CNTL) & ~RB_CNTL_RB_ENABLE);
	gc_w(sc, SDMA0_GFX_IB_CNTL,
	    gc_r(sc, SDMA0_GFX_IB_CNTL) & ~IB_CNTL_IB_ENABLE);
	gc_w(sc, SDMA0_FREEZE, gc_r(sc, SDMA0_FREEZE) | FREEZE_FREEZE);
	for (us = 0; us < 1000; us++) {
		if (((frz = gc_r(sc, SDMA0_FREEZE)) & FREEZE_FROZEN) != 0)
			break;
		DELAY(1);
	}
	if ((frz & FREEZE_FROZEN) == 0 &&
	    (gc_r(sc, SDMA0_STATUS1_REG) & 0x3ff) != 0x3ff) {
		gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) |
		    F32_CNTL_HALT);
		(void)rdna2_rlc_safe_mode(sc, false);
		mtx_unlock(&sc->hq_mtx);
		sc->sdma_wedged = true;
		device_printf(sc->dev, "sdma: would not freeze (FREEZE %#x, "
		    "STATUS1 %#x); engine halted until a GPU reset\n",
		    frz, gc_r(sc, SDMA0_STATUS1_REG));
		rdna2_fe_kick(sc, 0);	/* the service task resets GFX */
		mtx_unlock(&sc->sdma_mtx);
		return (EIO);
	}
	gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) | F32_CNTL_HALT);
	gc_w(sc, SDMA0_CNTL, gc_r(sc, SDMA0_CNTL) & ~CNTL_UTC_L1_ENABLE);
	v = gc_r(sc, GRBM_SOFT_RESET);
	gc_w(sc, GRBM_SOFT_RESET, v | GRBM_SOFT_RESET_SDMA0);
	(void)gc_r(sc, GRBM_SOFT_RESET);
	DELAY(50);
	gc_w(sc, GRBM_SOFT_RESET, v & ~GRBM_SOFT_RESET_SDMA0);
	(void)gc_r(sc, GRBM_SOFT_RESET);
	DELAY(50);
	gc_w(sc, SDMA0_FREEZE, gc_r(sc, SDMA0_FREEZE) & ~FREEZE_FREEZE);
	(void)rdna2_rlc_safe_mode(sc, false);
	mtx_unlock(&sc->hq_mtx);

	sdma_void_unlanded(sc);
	sc->sdma_resets++;
	sdma_start(sc);
	sdma_report(sc, "after the reset");
	mtx_unlock(&sc->sdma_mtx);
	device_printf(sc->dev, "sdma: engine reset (%u so far; safe mode %d); "
	    "unlanded copy work fails, copy queues run on\n",
	    sc->sdma_resets, err);
	return (0);
}

/*
 * The engine could not be reset: halt it so it touches no client memory
 * again. Copy work fails with EIO from here until the GPU reset this asks
 * the client node's service task for (rdna2_recover.c).
 */
void
rdna2_sdma_wedge(struct rdna2_softc *sc)
{
	volatile uint32_t *wb = sdma_page[1];

	mtx_lock(&sc->sdma_mtx);
	if (!sc->sdma_wedged) {
		sc->sdma_wedged = true;
		sdma_report(sc, "wedged");
		device_printf(sc->dev, "sdma: fence %#x of %#x, rptr wb %#x of "
		    "wptr %#x; engine halted until a GPU reset\n",
		    wb[WB_FENCE / 4], sdma_seq, wb[WB_RPTR / 4],
		    sdma_wptr << 2);
		rdna2_fe_kick(sc, 0);
		gc_w(sc, SDMA0_GFX_RB_CNTL,
		    gc_r(sc, SDMA0_GFX_RB_CNTL) & ~RB_CNTL_RB_ENABLE);
		gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) |
		    F32_CNTL_HALT);
	}
	mtx_unlock(&sc->sdma_mtx);
}

/*
 * Before a GFX reset under open clients (rdna2_recover.c): ring off and
 * the engine halted, without waiting for it. Returns whether it ran, for
 * rdna2_sdma_restore.
 */
bool
rdna2_sdma_quiesce(struct rdna2_softc *sc)
{
	bool was_on;

	(void)rdna2_ih_drain(sc, NULL);	/* traps that landed count */
	mtx_lock(&sc->sdma_mtx);
	was_on = sdma_on;
	if (sdma_on) {
		gc_w(sc, SDMA0_GFX_RB_CNTL,
		    gc_r(sc, SDMA0_GFX_RB_CNTL) & ~RB_CNTL_RB_ENABLE);
		gc_w(sc, SDMA0_GFX_IB_CNTL,
		    gc_r(sc, SDMA0_GFX_IB_CNTL) & ~IB_CNTL_IB_ENABLE);
		gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) |
		    F32_CNTL_HALT);
	}
	mtx_unlock(&sc->sdma_mtx);
	return (was_on);
}

/*
 * After the reset and the firmware reload: unlanded copy work fails (its
 * queues' dead ranges), the wedge mark goes, and a fresh ring starts if
 * the engine ran before. Copy queues run on.
 */
void
rdna2_sdma_restore(struct rdna2_softc *sc, bool was_on)
{
	mtx_lock(&sc->sdma_mtx);
	sdma_void_unlanded(sc);
	sc->sdma_wedged = false;
	if (was_on) {
		sdma_start(sc);
		sdma_report(sc, "after the GPU reset");
	}
	mtx_unlock(&sc->sdma_mtx);
}

/* Ring off and engine halted (sdma_v5_2_enable(false)). */
void
rdna2_sdma_stop(struct rdna2_softc *sc)
{
	int i;

	if (!sdma_on)
		return;
	for (i = 0; i < 1000 && !(gc_r(sc, SDMA0_STATUS_REG) & STATUS_IDLE);
	    i++)
		DELAY(10);
	gc_w(sc, SDMA0_GFX_RB_CNTL,
	    gc_r(sc, SDMA0_GFX_RB_CNTL) & ~RB_CNTL_RB_ENABLE);
	gc_w(sc, SDMA0_GFX_IB_CNTL,
	    gc_r(sc, SDMA0_GFX_IB_CNTL) & ~IB_CNTL_IB_ENABLE);
	gc_w(sc, SDMA0_CNTL, gc_r(sc, SDMA0_CNTL) & ~(CNTL_TRAP_ENABLE |
	    CNTL_AUTO_CTXSW_ENABLE));
	gc_w(sc, SDMA0_F32_CNTL, gc_r(sc, SDMA0_F32_CNTL) | F32_CNTL_HALT);
	sdma_on = false;
}

/* After bus mastering is off: the GART still maps these until detach. */
void
rdna2_sdma_free(struct rdna2_softc *sc)
{
	u_int i;

	(void)sc;
	for (i = 0; i < SDMA_NPAGES; i++) {
		if (sdma_page[i] != NULL)
			contigfree(sdma_page[i], PAGE_SIZE, M_DEVBUF);
		sdma_page[i] = NULL;
	}
}

/* The engine's read pointer on the kernel ring (it moves while it works). */
uint32_t
rdna2_sdma_rptr(struct rdna2_softc *sc)
{
	return (gc_r(sc, SDMA0_GFX_RB_RPTR));
}

/* The sequence number after the newest that landed. */
uint32_t
rdna2_sdma_next(void)
{
	volatile uint32_t *wb = sdma_page[1];

	return (wb == NULL ? 0 : wb[WB_FENCE / 4] + 1);
}
