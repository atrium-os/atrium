/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_clean.c — the cleaner: before a queue passes to another owner, a
 * kernel dispatch on it clears what shaders leave behind on the shader
 * cores, which nothing else clears between VMIDs on gfx1036 (si_leftover;
 * docs/design/rdna2-shared-gfx-queue.md §0, §3): all LDS of the WGP, every
 * VGPR and every SGPR. Two dispatches, VMID 0, code and counters in GART
 * pages (rdna2_clean_gfx1036.h), each sized to fill the shader cores
 * exactly, with every wave resident at once (each waits on its dispatch's
 * counter until all are in), so they hold every slot together:
 *
 *   1. CLEAN_WG workgroups of 256 threads (8 waves) in WGP mode, each with
 *      64 KiB of LDS (the most one may have) and 256 VGPRs: on gfx1036's
 *      one WGP (4 SIMD32 of 1024 VGPRs, 128 KiB of LDS), 4 waves a SIMD,
 *      the whole VGPR file and LDS. Each zeroes its LDS, VGPRs and SGPRs.
 *   2. After a CS_PARTIAL_FLUSH, CLEAN_WG workgroups of 1024 threads (32
 *      waves) with 8 VGPRs: 16 waves a SIMD, every wave slot, each zeroing
 *      s0..s105, VCC and M0.
 *
 * It runs on a kernel compute queue of its own (rdna2_clean_handover),
 * after a WAIT_REG_MEM on the graphics ring's last fence when that ring
 * runs on across owners. The fence after it is an end-of-pipe RELEASE_MEM
 * (rdna2_hq.c hq_put), waited for before the new owner's queue is handed
 * back, so the new owner's first job follows it.
 * A counter short of its waves means they did not all fit at once (the
 * device is not the shape above, or another client's waves held slots):
 * the clean fails, EIO. It runs only when no other client queue is live
 * (rdna2_fe.c), after the last owner's queues stopped. Whether it covers
 * every physical register and byte of LDS is si_leftover's to show (the
 * cleaner on, and RDNA2_INJECT_NO_CLEAN as its control). Shared VGPRs
 * (SHARED_VGPR_CNT) come from the same file; si_leftover's wave64 reader
 * checks them.
 */
#include "rdna2.h"
#include "rdna2_gc.h"
#include "rdna2_clean_gfx1036.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define CLEAN_CODE_GART		0x00620000ull	/* code, code, counters */
#define CLEAN_SGPR_OFF		0x1000u
#define CLEAN_DATA_OFF		0x2000u
#define CLEAN_WG		2		/* workgroups a dispatch */
#define CLEAN_WAVES_A		(CLEAN_WG * 256 / 32)
#define CLEAN_WAVES_B		(CLEAN_WG * 1024 / 32)
#define CLEAN_SPINS		20000		/* a wave's looks, about 20 ms */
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
#define COMPUTE_USER_DATA_0	0x1be0
#define PACKET3_EVENT_WRITE	0x46
#define CS_PARTIAL_FLUSH	7
/* RSRC1: VGPRS (8-register granules), FLOAT_MODE 0xc0, WGP_MODE, MEM_ORDERED. */
#define CLEAN_RSRC1(granules, wgp) \
	(((granules) - 1u) | (0xc0u << 12) | ((uint32_t)(wgp) << 29) | \
	 0x40000000u)
/* RSRC2: 4 user SGPRs, TIDIG X only; LDS_SIZE in 512-byte units. */
#define CLEAN_RSRC2(lds)	(4u << 1 | ((lds) / 512u) << 15)
/* COMPUTE_DISPATCH_INITIATOR: SHADER_EN, FORCE_START_AT_000, ORDER_MODE,
 * CS_W32_EN. */
#define CLEAN_INITIATOR		(0x1u | 0x4u | 0x40u | 0x8000u)

/* The cleaner's IB, written through ib_put, which never passes `cap`. */
#define CLEAN_IB_DW		128
/* DMA_DATA: the CP waits for it, source this value, destination GDS. */
#define DMA_DATA_CP_SYNC	(1u << 31)
#define DMA_DATA_SRC_DATA	(2u << 29)
#define DMA_DATA_DST_GDS	(1u << 20)
#define DMA_DATA_RAW_WAIT	(1u << 30)
#define DMA_DATA_SRC_GDS	(1u << 29)
#define DMA_DATA_DST_L2		(3u << 20)
/* What gds_get brings back, in the counters' page past the counters. */
#define GDS_WAS_OFF		0x400u		/* 1 word */
#define GDS_NOW_OFF		0x800u		/* 2 KiB */
#define GDS_UNREAD		0x6d5a6d5au	/* nothing came back */
CTASSERT(GDS_NOW_OFF + 2048 <= PAGE_SIZE);
struct clean_ib {
	uint32_t	w[CLEAN_IB_DW];
	u_int		n;
	bool		over;	/* a write did not fit: the IB is not run */
};

static void
ib_put(struct clean_ib *ib, uint32_t v)
{
	if (ib->n < nitems(ib->w))
		ib->w[ib->n++] = v;
	else
		ib->over = true;
}

static void
clean_sh(struct rdna2_softc *sc, struct clean_ib *ib, uint32_t reg,
    const uint32_t *v, u_int n)
{
	u_int i;

	/* The shader-type bit: the ME (a graphics ring) takes these as CS. */
	ib_put(ib, PACKET3(PACKET3_SET_SH_REG, n) | PACKET3_SHADER_COMPUTE);
	ib_put(ib, sc->ip.gc.base[0] + reg - SET_SH_REG_START);
	for (i = 0; i < n; i++)
		ib_put(ib, v[i]);
}

static void
clean_dispatch(struct rdna2_softc *sc, struct clean_ib *ib, uint64_t code,
    uint32_t rsrc1, uint32_t rsrc2, uint32_t threads, uint32_t groups,
    uint64_t counter, uint32_t waves, uint32_t spins)
{
	const uint32_t ud[4] = { (uint32_t)counter, (uint32_t)(counter >> 32),
	    waves, spins };
	const uint32_t pgm[2] = { (uint32_t)(code >> 8),
	    (uint32_t)(code >> 40) };
	const uint32_t rsrc[2] = { rsrc1, rsrc2 };
	const uint32_t zero1[1] = { 0 }, all2[2] = { ~0u, ~0u };
	const uint32_t start[6] = { 0, 0, 0, threads, 1, 1 };

	clean_sh(sc, ib, COMPUTE_PGM_LO, pgm, 2);
	clean_sh(sc, ib, COMPUTE_PGM_RSRC1, rsrc, 2);
	clean_sh(sc, ib, COMPUTE_PGM_RSRC3, zero1, 1);
	clean_sh(sc, ib, COMPUTE_RESOURCE_LIMITS, zero1, 1);
	clean_sh(sc, ib, COMPUTE_STATIC_THREAD_MGMT_SE0, all2, 2);
	clean_sh(sc, ib, COMPUTE_TMPRING_SIZE, zero1, 1);
	clean_sh(sc, ib, COMPUTE_START_X, start, 6);
	clean_sh(sc, ib, COMPUTE_USER_DATA_0, ud, 4);
	ib_put(ib, PACKET3(PACKET3_DISPATCH_DIRECT, 3) | PACKET3_SHADER_COMPUTE);
	ib_put(ib, groups);
	ib_put(ib, 1);
	ib_put(ib, 1);
	ib_put(ib, CLEAN_INITIATOR);
}

/*
 * The waves above fill one WGP of 4 SIMD32, each with 1024 VGPRs a lane
 * and 16 wave slots, and 128 KiB of LDS. The GC table (the part as built,
 * before harvesting) must say exactly that: on a larger part they would
 * all fit and leave the rest uncleaned. A harvested part is smaller, and
 * then the waves do not all fit (the counters fall short).
 */
static int
clean_shape(struct rdna2_softc *sc)
{
	const struct rdna2_gc_info *g = &sc->gcinfo;

	if (sc->gcinfo_ok && g->num_se == 1 && g->num_sa_per_se == 1 &&
	    g->num_wgp0_per_sa + g->num_wgp1_per_sa == 1 &&
	    g->num_gprs == 1024 && g->max_waves_per_simd == 16 &&
	    g->lds_size_kib == 64)
		return (0);
	device_printf(sc->dev, "clean: the device is not the shape the cleaner "
	    "fills (GC table %s: %u SE, %u SA a SE, %u+%u WGP a SA, %u VGPRs, "
	    "%u waves a SIMD, %u KiB LDS a CU): the queue is not handed over\n",
	    sc->gcinfo_ok ? "read" : "missing", g->num_se, g->num_sa_per_se,
	    g->num_wgp0_per_sa, g->num_wgp1_per_sa, g->num_gprs,
	    g->max_waves_per_simd, g->lds_size_kib);
	return (EIO);
}

/*
 * The code pages: made and mapped once, at attach (rdna2_clean_prepare,
 * root's), so no client can choose when or after what they are mapped,
 * and kept until detach (a GPU reset leaves them). Map, flush, use: the
 * PTEs are written through the BAR, so until the GART flush (HDP, then
 * both hubs' TLBs) the cleaner's fetches and counter writes may still go
 * by the unmapped entries, to the dummy page, and its waves never see
 * each other arrive (run igpu-20261226T175606Z-cleanflake, round A). All
 * or nothing: on an error no page is kept.
 */
static int
clean_code(struct rdna2_softc *sc, bool flush)
{
	int err = 0, i;

	if (sc->clean_page[2] != NULL)
		return (0);
	for (i = 0; i < 3 && err == 0; i++) {
		sc->clean_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		err = rdna2_gart_map(sc, CLEAN_CODE_GART + i * PAGE_SIZE,
		    vtophys(sc->clean_page[i]));
	}
	if (err == 0) {
		memcpy(sc->clean_page[0], clean_vgpr_lds,
		    sizeof(clean_vgpr_lds));
		memcpy(sc->clean_page[1], clean_sgpr, sizeof(clean_sgpr));
		wmb();
		if (flush)
			err = rdna2_gart_flush(sc);
	}
	if (err != 0) {
		device_printf(sc->dev, "clean: its pages were not mapped (%d)\n",
		    err);
		rdna2_clean_free(sc);
	}
	return (err);
}

/*
 * At every handover, after the clean (its ACQUIRE_MEM wrote GL2 back) and
 * with its waves stopped: the dummy page is zeroed. It is the hubs' fault
 * default for every context, so a client's access to an unmapped address
 * reads or writes it: unzeroed, the last owner could leave words there
 * for the next owner's unmapped reads. A cleaner that ran by unflushed
 * entries wrote its counters there too. Counted (dummy_dirty) and said.
 */
static void
clean_dummy_check(struct rdna2_softc *sc)
{
	volatile uint32_t *d = sc->dummy;
	u_int i, n = 0;

	if (d == NULL)
		return;
	rmb();
	for (i = 0; i < PAGE_SIZE / 4; i++)
		if (d[i] != 0)
			n++;
	if (n == 0)
		return;
	sc->dummy_dirty++;
	device_printf(sc->dev, "clean: the dummy page held %u non-zero words "
	    "(the first two %#x %#x): zeroed\n", n, d[0], d[1]);
	memset(sc->dummy, 0, PAGE_SIZE);
	wmb();
}

/* At attach, before any client node exists. */
int
rdna2_clean_prepare(struct rdna2_softc *sc)
{
	if ((sc->inject & RDNA2_INJECT_CLEAN_LATE) != 0) {
		device_printf(sc->dev, "clean: inject: its pages are mapped at "
		    "the first clean, with no flush after\n");
		return (0);
	}
	return (clean_code(sc, true));
}

/*
 * What a client can set counting or tracing goes off and to zero, so it does
 * not measure the next owner's work, or show the next what it measured. By
 * register, not in the switch sequence: a compute client can set them too.
 * Nothing of any client's runs, and GFX is held on.
 */
static void
clean_counters(struct rdna2_softc *sc)
{
	uint32_t v, st = 0;
	bool traced;
	u_int i;

	if (sc->ip.gc.nbase < 2 ||
	    (sc->turn_test & RDNA2_TURN_TEST_PERF) != 0)
		return;
	mtx_lock(&sc->hq_mtx);		/* GRBM_GFX_INDEX */
	gc1_w(sc, GRBM_GFX_INDEX, GRBM_GFX_INDEX_BCAST);
	gc1_w(sc, CP_PERFMON_CNTL, 0);	/* the streaming ones' state too */
	gc1_w(sc, RLC_PERFMON_CNTL, 0);
	gc1_w(sc, RLC_PERFMON_CLK_CNTL, 0);
	v = gc_r(sc, SQ_THREAD_TRACE_CTRL);
	traced = (v & SQ_THREAD_TRACE_MODE) != 0;
	if (traced) {
		st = gc_r(sc, SQ_THREAD_TRACE_STATUS);
		gc_w(sc, SQ_THREAD_TRACE_CTRL, v & ~SQ_THREAD_TRACE_MODE);
	}
	/* Its buffers: the next owner neither learns nor writes to them. */
	for (i = 0; i < 4; i++)
		gc_w(sc, SQ_THREAD_TRACE_BUF0_BASE + i, 0);
	v = traced ? gc_r(sc, SQ_THREAD_TRACE_STATUS) : 0;
	mtx_unlock(&sc->hq_mtx);
	if (traced)
		device_printf(sc->dev, "clean: the last owner left a thread "
		    "trace running: off (status %#x, then %#x)\n", st, v);
}

/*
 * All of GDS to zero, from VMID 0, which alone has a range in it: a client's
 * registers may reach it past its closed range (kenv clean_gds).
 */
static void
clean_gds_put(struct rdna2_softc *sc, struct clean_ib *ib)
{
	gc_w(sc, GDS_VMID_BASE(0), 0);
	gc_w(sc, GDS_VMID_SIZE(0), GDS_BYTES);
	ib_put(ib, PACKET3(PACKET3_DMA_DATA, 5));
	ib_put(ib, DMA_DATA_CP_SYNC | DMA_DATA_SRC_DATA | DMA_DATA_DST_GDS);
	ib_put(ib, 0);			/* the value */
	ib_put(ib, 0);
	ib_put(ib, 0);			/* from GDS's first byte */
	ib_put(ib, 0);
	ib_put(ib, DMA_DATA_RAW_WAIT | GDS_BYTES);
}

/*
 * Clean the shader cores from queue `q` (VMID 0) and wait for it. 0 when
 * it ran, or when RDNA2_INJECT_NO_CLEAN (the control) skips it; an error
 * when it did not land: the caller must not hand the queue over.
 */
int
rdna2_clean_run(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	struct clean_ib ib;		/* 520 bytes of stack */
	bool hang = (sc->inject & RDNA2_INJECT_CLEAN_HANG) != 0 &&
	    sc->clean_hangs < RDNA2_CLEAN_HANGS;
	sbintime_t t0 = sbinuptime();
	u_int to0 = sc->hq_wait_timeouts;
	u_int ms;
	volatile uint32_t *cnt;
	uint64_t gva;
	uint32_t seq, gseq;
	int err, gf;

	if ((sc->inject & RDNA2_INJECT_NO_CLEAN) != 0)
		return (0);
	if ((err = clean_shape(sc)) != 0)
		return (err);
	if (sc->clean_page[2] == NULL) {
		if ((sc->inject & RDNA2_INJECT_CLEAN_LATE) == 0) {
			device_printf(sc->dev, "clean: its pages were not mapped "
			    "at attach\n");
			return (EIO);
		}
		if ((err = clean_code(sc, false)) != 0)
			return (err);
	}
	clean_counters(sc);
	memset(&ib, 0, sizeof(ib));
	cnt = sc->clean_page[2];
	cnt[0] = 0;
	cnt[1] = 0;
	wmb();
	/*
	 * The graphics ring's last fence first: the last owner's graphics
	 * work is all done before the clean starts. Stopped queues have
	 * none; the shared ring (gfx_share) runs on across owners.
	 */
	mtx_lock(&sc->hq_mtx);
	gf = rdna2_hq_fence(sc, sc->gq_ring, &gva, &gseq);
	if (gf == RDNA2_FENCE_REFUSE) {
		mtx_unlock(&sc->hq_mtx);
		return (EAGAIN);	/* a GPU reset is owed: not cleaned */
	}
	if (!q->gfx && q->ring == NULL && gf == RDNA2_FENCE_WAIT) {
		ib_put(&ib, PACKET3(PACKET3_WAIT_REG_MEM, 5));
		ib_put(&ib, 5u | 1u << 4);	/* >=, memory, ME */
		ib_put(&ib, (uint32_t)gva);
		ib_put(&ib, (uint32_t)(gva >> 32));
		ib_put(&ib, gseq);
		ib_put(&ib, ~0u);
		ib_put(&ib, 4);
	}
	mtx_unlock(&sc->hq_mtx);
	if (ib.n + ACQUIRE_MEM_DW <= nitems(ib.w)) {
		rdna2_pkt_acquire_all(ib.w + ib.n);	/* no cached counter */
		ib.n += ACQUIRE_MEM_DW;
	} else
		ib.over = true;
	clean_dispatch(sc, &ib, CLEAN_CODE_GART, CLEAN_RSRC1(32, 1),
	    CLEAN_RSRC2(65536), 256, CLEAN_WG, CLEAN_CODE_GART +
	    CLEAN_DATA_OFF, hang ? CLEAN_WAVES_A + 1 : CLEAN_WAVES_A,
	    hang ? ~0u : CLEAN_SPINS);
	/* The first dispatch's waves end before the second's start. */
	ib_put(&ib, PACKET3(PACKET3_EVENT_WRITE, 0) | PACKET3_SHADER_COMPUTE);
	ib_put(&ib, CS_PARTIAL_FLUSH | (4u << 8));
	clean_dispatch(sc, &ib, CLEAN_CODE_GART + CLEAN_SGPR_OFF,
	    CLEAN_RSRC1(1, 1), CLEAN_RSRC2(0), 1024, CLEAN_WG,
	    CLEAN_CODE_GART + CLEAN_DATA_OFF + 4, CLEAN_WAVES_B, CLEAN_SPINS);
	if (sc->clean_gds)
		clean_gds_put(sc, &ib);
	if ((sc->inject & RDNA2_INJECT_CLEAN_OVER) != 0)
		for (u_int i = 0; i < CLEAN_IB_DW; i++)
			ib_put(&ib, PACKET3(PACKET3_NOP, 0x3fff));
	if (hang) {
		sc->clean_hangs++;
		device_printf(sc->dev, "clean: inject: this clean hangs (%u of "
		    "%d)\n", sc->clean_hangs, RDNA2_CLEAN_HANGS);
	}
	if (ib.over) {
		device_printf(sc->dev, "clean: the IB does not fit %zu dwords\n",
		    nitems(ib.w));
		return (EIO);
	}
	if ((err = rdna2_hq_submit(sc, q, ib.w, ib.n, &seq)) != 0 ||
	    (err = rdna2_hq_wait(sc, q, seq, CLEAN_MS)) != 0) {
		rmb();
		device_printf(sc->dev, "clean: the cleaner did not land (%d) on "
		    "%s; waves in: %u of %u, then %u of %u; the queue is not "
		    "handed over\n", err, q->gfx ? "the graphics ring" :
		    "a kernel compute queue", cnt[0], CLEAN_WAVES_A, cnt[1],
		    CLEAN_WAVES_B);
		rdna2_hq_report(sc, q, "the cleaner's");
		return (err);
	}
	rmb();
	if (cnt[0] != CLEAN_WAVES_A || cnt[1] != CLEAN_WAVES_B) {
		device_printf(sc->dev, "clean: waves resident at once %u of %u "
		    "and %u of %u: the queue is not handed over\n", cnt[0],
		    CLEAN_WAVES_A, cnt[1], CLEAN_WAVES_B);
		return (EIO);
	}
	if (sc->clean_gds)
		sc->gds_owed = false;
	t0 = sbinuptime() - t0;
	ms = (u_int)(t0 / SBT_1MS);
	if (ms > sc->clean_ms_max)
		sc->clean_ms_max = ms;
	sc->clean_us_last = (u_int)(t0 / SBT_1US);
	if (sc->clean_us_last > sc->clean_us_max)
		sc->clean_us_max = sc->clean_us_last;
	sc->clean_wait_timeouts = sc->hq_wait_timeouts - to0;
	sc->cleans++;
	return (0);
}

/* A free MEC slot for a kernel queue, taken; or the count of slots: none. */
static u_int
clean_slot(struct rdna2_softc *sc)
{
	const u_int n = RDNA2_HQ_PIPES * rdna2_hq_queues(sc);
	u_int slot;

	mtx_lock(&sc->hq_mtx);
	for (slot = 1; slot < n; slot++)
		if (rdna2_hq_slot_ok(sc, slot) &&
		    ((sc->hq_slots | sc->hq_bad) & (1u << slot)) == 0) {
			sc->hq_slots |= 1u << slot;
			break;
		}
	mtx_unlock(&sc->hq_mtx);
	return (slot);
}

/*
 * GDS from `from` to the cleaner's data page at `off`, by the CP as VMID 0. The
 * registers (gds_word_reg) are not trusted for this: they read all ones.
 */
static void
gds_get(struct clean_ib *ib, uint32_t from, uint32_t off, uint32_t bytes)
{
	ib_put(ib, PACKET3(PACKET3_DMA_DATA, 5));
	ib_put(ib, DMA_DATA_CP_SYNC | DMA_DATA_SRC_GDS | DMA_DATA_DST_L2);
	ib_put(ib, from);
	ib_put(ib, 0);
	ib_put(ib, (uint32_t)(CLEAN_CODE_GART + CLEAN_DATA_OFF + off));
	ib_put(ib, 0);
	ib_put(ib, DMA_DATA_RAW_WAIT | bytes);
}

/*
 * hq_try 4: hold or let go of safe mode; how deep it was held before. *gen is
 * set on the way in; a GPU reset since then has let go of it already.
 */
static u_int
gds_safe(struct rdna2_softc *sc, bool on, u_int *gen)
{
	u_int depth;
	int err;

	mtx_lock(&sc->hq_mtx);
	if (on)
		*gen = sc->safe_gen;
	else if (*gen != sc->safe_gen) {
		mtx_unlock(&sc->hq_mtx);
		device_printf(sc->dev, "hq_try: a GPU reset ended safe mode\n");
		return (0);
	}
	depth = sc->safe_depth;
	if ((err = rdna2_rlc_safe_mode(sc, on)) != 0)
		device_printf(sc->dev, "hq_try: safe mode %s: no answer\n",
		    on ? "on" : "off");
	mtx_unlock(&sc->hq_mtx);
	return (depth);
}

/* Run a kernel job on a compute queue of its own and wait. gds_sx held. */
static int
gds_job_run(struct rdna2_softc *sc, struct clean_ib *ib, const char *what)
{
	const u_int n = RDNA2_HQ_PIPES * rdna2_hq_queues(sc);
	const bool safe = (sc->hq_try & 4) != 0;
	struct rdna2_hq *q;
	uint32_t seq;
	u_int slot, sent = 0, due, gen = 0;
	const char *at = "create";
	int err;

	sx_assert(&sc->gds_sx, SX_XLOCKED);
	if (ib->over)
		return (ENOSPC);
	if ((slot = clean_slot(sc)) == n)
		return (EBUSY);
	q = malloc(sizeof(*q), M_DEVBUF, M_WAITOK | M_ZERO);
	if (safe)
		(void)gds_safe(sc, true, &gen);
	err = rdna2_hq_create(sc, q, slot % RDNA2_HQ_PIPES,
	    slot / RDNA2_HQ_PIPES);
	if (err == 0) {
		at = "submit";
		mtx_lock(&sc->hq_mtx);
		sent = sc->safe_depth;
		mtx_unlock(&sc->hq_mtx);
		err = rdna2_hq_submit(sc, q, ib->w, ib->n, &seq);
	}
	if (err == 0) {
		at = "wait";
		err = rdna2_hq_wait(sc, q, seq, CLEAN_MS);
	}
	if (safe) {
		due = gds_safe(sc, false, &gen);
		device_printf(sc->dev, "hq_try: safe mode depth %u at the "
		    "submit, %u at the fence\n", sent, due);
	}
	if (err != 0) {
		device_printf(sc->dev, "gds: %s on pipe %u queue %u failed at "
		    "its %s (%d)\n", what, slot % RDNA2_HQ_PIPES,
		    slot / RDNA2_HQ_PIPES, at, err);
		if (at[0] == 'w') {
			rdna2_hq_report(sc, q, "with a GDS job that did not land");
			rdna2_gmc_report(sc, "after a lost GDS job");
			device_printf(sc->dev, "gds: that job %s\n",
			    rdna2_hq_wait(sc, q, seq, 2000) == 0 ?
			    "landed late" : "did not land late either");
		}
	}
	rdna2_hq_reread(sc, q);		/* only a queue that is live */
	if (rdna2_trail != 0 && rdna2_slow_live)
		device_printf(sc->dev, "gds: %s: %d; EOP_RPTR %#x EOP_WPTR %#x "
		    "found, EOP_RPTR %#x once active; RLC_PG_CNTL %#x\n", what,
		    err, q->eop_was[0], q->eop_was[1], q->eop_made,
		    gc1_r(sc, RLC_PG_CNTL));
	rdna2_hq_stop(sc, q);		/* no-op when it was not made */
	rdna2_hq_free(q);
	free(q, M_DEVBUF);
	mtx_lock(&sc->hq_mtx);
	sc->hq_slots &= ~(1u << slot);	/* hq_bad keeps it if it stuck */
	mtx_unlock(&sc->hq_mtx);
	rmb();
	return (err);
}

static int
gds_job(struct rdna2_softc *sc, struct clean_ib *ib)
{
	struct clean_ib nop;

	if ((sc->hq_try & 16) != 0) {
		memset(&nop, 0, sizeof(nop));
		ib_put(&nop, PACKET3(PACKET3_NOP, 0));
		ib_put(&nop, 0);
		device_printf(sc->dev, "hq_try: the throwaway job: %d\n",
		    gds_job_run(sc, &nop, "throwaway"));
	}
	return (gds_job_run(sc, ib, "job"));
}

/*
 * Zero GDS and read its first and last KiB back: 0 only when both are zero.
 * `was`: its first word before.
 */
static int
gds_zero_run(struct rdna2_softc *sc, uint32_t *was)
{
	struct clean_ib ib;
	uint32_t *d;
	u_int i;
	int err;

	*was = GDS_UNREAD;
	if ((sc->turn_test & (RDNA2_TURN_TEST_GDS_FAIL |
	    RDNA2_TURN_TEST_GDS_ONCE)) != 0) {
		sc->turn_test &= ~RDNA2_TURN_TEST_GDS_ONCE;
		return (EIO);
	}
	if (sc->clean_page[2] == NULL)	/* not mapped at attach */
		return (ENXIO);
	d = (uint32_t *)sc->clean_page[2];
	memset(&ib, 0, sizeof(ib));
	gds_get(&ib, 0, GDS_WAS_OFF, 4);
	clean_gds_put(sc, &ib);
	gds_get(&ib, 0, GDS_NOW_OFF, 1024);
	gds_get(&ib, GDS_BYTES - 1024, GDS_NOW_OFF + 1024, 1024);
	sx_xlock(&sc->gds_sx);
	d[GDS_WAS_OFF / 4] = GDS_UNREAD;
	for (i = 0; i < 512; i++)
		d[GDS_NOW_OFF / 4 + i] = GDS_UNREAD;
	wmb();
	if ((err = gds_job(sc, &ib)) == 0) {
		*was = d[GDS_WAS_OFF / 4];
		for (i = 0; i < 512 && err == 0; i++)
			if (d[GDS_NOW_OFF / 4 + i] != 0) {
				device_printf(sc->dev, "gds: after the zeroing "
				    "job word %u of its first and last KiB "
				    "reads %#x\n", i, d[GDS_NOW_OFF / 4 + i]);
				err = EIO;
			}
	}
	sx_xunlock(&sc->gds_sx);
	return (err);
}

/*
 * GDS's first word, by the CP as VMID 0: read, or `set` and read back. For
 * sysctl gds_word. The caller holds reset_sx shared and GFX on.
 */
int
rdna2_gds_word(struct rdna2_softc *sc, uint32_t *v, bool set)
{
	struct clean_ib ib;
	uint32_t *d;
	int err;

	if (sc->clean_page[2] == NULL)
		return (ENXIO);
	d = (uint32_t *)sc->clean_page[2];
	memset(&ib, 0, sizeof(ib));
	gc_w(sc, GDS_VMID_BASE(0), 0);
	gc_w(sc, GDS_VMID_SIZE(0), GDS_BYTES);
	if (set) {
		ib_put(&ib, PACKET3(PACKET3_DMA_DATA, 5));
		ib_put(&ib, DMA_DATA_CP_SYNC | DMA_DATA_SRC_DATA |
		    DMA_DATA_DST_GDS);
		ib_put(&ib, *v);
		ib_put(&ib, 0);
		ib_put(&ib, 0);
		ib_put(&ib, 0);
		ib_put(&ib, DMA_DATA_RAW_WAIT | 4);
	}
	gds_get(&ib, 0, GDS_WAS_OFF, 4);
	sx_xlock(&sc->gds_sx);
	d[GDS_WAS_OFF / 4] = GDS_UNREAD;
	wmb();
	if ((err = gds_job(sc, &ib)) == 0)
		*v = d[GDS_WAS_OFF / 4];
	sx_xunlock(&sc->gds_sx);
	return (err);
}

/*
 * GDS to zero at attach, before any client node, and in each recovery, before
 * any client's work runs again: what an earlier driver or owner left there is
 * nobody's to read. A failure is counted (gds_zero_failed) and left to the
 * next handover; until then no recovery tries again, so a job that itself
 * needs a GPU reset can't cause one after another.
 */
void
rdna2_gds_zero(struct rdna2_softc *sc, const char *when)
{
	uint32_t was;
	int err;

	if (sc->ip.gc.nbase < 2 || sc->gds_owed || sc->gds_zero_bad)
		return;
	if ((err = gds_zero_run(sc, &was)) != 0) {
		sc->gds_owed = true;
		sc->gds_zero_failed++;
	}
	device_printf(sc->dev, "gds: %s: %s (%d); its first word was %#x\n",
	    when, err == 0 ? "zeroed" : "NOT ZEROED, tried again at the next "
	    "handover", err, was);
}

/*
 * At a handover, before its clean, when the above failed. With clean_gds the
 * clean itself zeroes GDS, or fails. Without, and with every client's range
 * closed (rdna2_gds_close), no client can read it: this second try is the last,
 * and the handover goes on whatever comes of it (0). Where a client may have a
 * range (gds_reach) a failure is returned: no handover until a GPU reset and a
 * try that works.
 */
int
rdna2_gds_retry(struct rdna2_softc *sc)
{
	uint32_t was;
	bool reach = sc->gds_reach;
	int err;

	if (sc->clean_gds || (!sc->gds_owed && !(sc->gds_zero_bad && reach)))
		return (0);
	if ((err = gds_zero_run(sc, &was)) != 0)
		sc->gds_zero_failed++;
	sc->gds_owed = err != 0 && reach;
	sc->gds_zero_bad = err != 0 && !reach;
	device_printf(sc->dev, "gds: second try: %s (%d)\n", err == 0 ?
	    "zeroed" : reach ? "NOT ZEROED, and a client may read it: no "
	    "handover" : "NOT ZEROED, not tried again: it keeps what it held",
	    err);
	return (reach ? err : 0);
}

/*
 * The handover's clean, on a kernel compute queue (VMID 0) made on a free
 * MEC slot for it and stopped after: the graphics pipe keeps back part of
 * the shader cores for itself, so there the waves do not all fit at once
 * (run igpu-20261226T160451Z, and RDNA2_INJECT_CLEAN_ON_GQ to see it).
 * LDS and the register files are the CU's, shared by both pipes, so this
 * cleans for a graphics queue's next owner too. Exclusivity
 * (rdna2_fe.c) means no other owner's waves are live.
 */
int
rdna2_clean_handover(struct rdna2_softc *sc)
{
	const u_int n = RDNA2_HQ_PIPES * rdna2_hq_queues(sc);
	struct rdna2_hq *cq;
	u_int slot;
	int err;

	if ((slot = clean_slot(sc)) == n) {
		device_printf(sc->dev, "clean: no MEC slot free for the "
		    "cleaner\n");
		return (EBUSY);
	}
	cq = malloc(sizeof(*cq), M_DEVBUF, M_WAITOK | M_ZERO);
	/* Slot k is pipe k % 4, queue k / 4, as rdna2_fe.c's. */
	err = rdna2_hq_create(sc, cq, slot % RDNA2_HQ_PIPES,
	    slot / RDNA2_HQ_PIPES);
	if (err == 0)
		err = rdna2_clean_run(sc, cq);
	else
		device_printf(sc->dev, "clean: the cleaner's queue was not made "
		    "(%d)\n", err);
	rdna2_hq_stop(sc, cq);		/* no-op when it was not made */
	if ((sc->inject & RDNA2_INJECT_NO_CLEAN) == 0)	/* the control: none */
		clean_dummy_check(sc);
	rdna2_hq_free(cq);
	mtx_lock(&sc->hq_mtx);
	sc->hq_slots &= ~(1u << slot);	/* hq_bad keeps it if it stuck */
	mtx_unlock(&sc->hq_mtx);
	free(cq, M_DEVBUF);
	return (err);
}

/*
 * The same with turns on (rdna2_turn.c), where client queues are live and may
 * hold every other slot: a queue of its own in RDNA2_CLEAN_SLOT, made at the
 * first handover and kept. A GPU reset programs it again like any other. After
 * a clean that failed it is stopped, and made again at the next. From the
 * service task only.
 */
int
rdna2_clean_turn(struct rdna2_softc *sc)
{
	int err;

	if (sc->clean_q != NULL && !sc->clean_q->live)
		rdna2_clean_turn_free(sc);	/* lost to a GPU reset */
	if (sc->clean_q == NULL) {
		sc->clean_q = malloc(sizeof(*sc->clean_q), M_DEVBUF,
		    M_WAITOK | M_ZERO);
		err = rdna2_hq_create(sc, sc->clean_q, RDNA2_CLEAN_SLOT %
		    RDNA2_HQ_PIPES, RDNA2_CLEAN_SLOT / RDNA2_HQ_PIPES);
		if (err != 0) {
			device_printf(sc->dev, "clean: the cleaner's queue was "
			    "not made (%d)\n", err);
			rdna2_clean_turn_free(sc);
			return (err);
		}
	}
	err = rdna2_clean_run(sc, sc->clean_q);
	if (err != 0)
		rdna2_clean_turn_free(sc);
	if ((sc->inject & RDNA2_INJECT_NO_CLEAN) == 0)
		clean_dummy_check(sc);
	return (err);
}

void
rdna2_clean_turn_free(struct rdna2_softc *sc)
{
	if (sc->clean_q == NULL)
		return;
	rdna2_hq_stop(sc, sc->clean_q);	/* no-op when it is not live */
	rdna2_hq_free(sc->clean_q);
	free(sc->clean_q, M_DEVBUF);
	sc->clean_q = NULL;
}

void
rdna2_clean_free(struct rdna2_softc *sc)
{
	bool live = sc->gmc_on;
	int i;

	/*
	 * Dummy, flush, free: no cached translation may name a page given
	 * back. At detach the hubs and bus mastering are already off
	 * (rdna2_gmc_stop), so nothing on the GPU can reach the pages.
	 */
	for (i = 0; i < 3; i++)
		if (live && sc->clean_page[i] != NULL)
			(void)rdna2_gart_map(sc, CLEAN_CODE_GART + i * PAGE_SIZE,
			    sc->dummy_pa);
	if (live && rdna2_gart_flush(sc) != 0) {
		/* The hub is wedged: keep the pages (a leak) sooner than free them. */
		device_printf(sc->dev, "clean: the GART flush failed: its pages "
		    "are kept\n");
		for (i = 0; i < 3; i++)
			sc->clean_page[i] = NULL;
		return;
	}
	for (i = 0; i < 3; i++)
		if (sc->clean_page[i] != NULL) {
			contigfree(sc->clean_page[i], PAGE_SIZE, M_DEVBUF);
			sc->clean_page[i] = NULL;
		}
}
