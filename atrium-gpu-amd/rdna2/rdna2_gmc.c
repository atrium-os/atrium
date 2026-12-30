/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_gmc.c — stage 3 of the RDNA2 iGPU bring-up (docs/spec/
 * atrium-gpu-amd-rdna2.md): the two GPUVM hubs (GFXHUB 2.1 in GC 10.3,
 * MMHUB 2.3) with a GART for VMID 0, and IH ring 0 (OSSSYS 5.2).
 *
 * Interface: Linux's MIT-licensed gmc_v10_0.c, gfxhub_v2_1.c, mmhub_v2_3.c,
 * navi10_ih.c and nbio_v7_2.c; offsets from gc_10_3_0_offset.h,
 * mmhub_2_3_0_offset.h, osssys_5_0_0_offset.h, nbio_7_2_0_offset.h. Every
 * field written here has the same position in the GCVM_* and MMVM_*
 * sh_mask.h. The hubs differ in register offsets, their segment, how far
 * apart their contexts and invalidation engines are, and the invalidate
 * semaphore (MMHUB only). Nothing is shared with the RDNA4 module's gmc12.c
 * (design §3.3); the shape is the same.
 *
 * Layout (amdgpu's for an APU): VRAM is the carve-out at FB_LOCATION
 * (MC 0xF4_0000_0000 here), backed by system memory at FB_OFFSET. AGP is
 * off. A 512 MiB GART sits at MC 0, one level (depth 0), with its table in
 * the carve-out at GART_TABLE_OFF. Unmapped GART pages fault to a zeroed
 * system page. Contexts 1-15 stay off until stage 5 binds a VM.
 *
 * The IH ring is in system memory by bus address (amdgpu's use_bus_addr
 * for IH 5.x, MC_SPACE 1), so the driver enables bus mastering while the
 * ring is up. With an MSI (stage 4) the handler drains the ring; without
 * one, rdna2_ih_drain is called to poll it. Either way it prints each entry.
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#include <vm/vm.h>
#include <vm/pmap.h>

/* Carve-out layout: PSP uses 64-66 MiB and the TMR 128-138 MiB. */
#define GART_TABLE_OFF		(80u << 20)
#define GART_PAGES		(RDNA2_GART_SIZE >> PAGE_SHIFT)
#define GART_TABLE_SIZE		(GART_PAGES * 8)		/* 1 MiB */
#define SCRATCH_OFF		(GART_TABLE_OFF + GART_TABLE_SIZE)
#define GMC_LAYOUT_END		(SCRATCH_OFF + PAGE_SIZE)

/* PTE bits (amdgpu_vm.h, gmc_v10_0.c): GFX9/10 layout. */
#define PTE_VALID		(1ull << 0)
#define PTE_SYSTEM		(1ull << 1)
#define PTE_SNOOPED		(1ull << 2)
#define PTE_EXECUTABLE		(1ull << 4)
#define PTE_READABLE		(1ull << 5)
#define PTE_WRITEABLE		(1ull << 6)
#define PTE_MTYPE_NV10_UC	(3ull << 48)

/* Fields, identical in GCVM_* and MMVM_* (gc_10_3_0 / mmhub_2_3_0 sh_mask). */
#define L1_TLB_ENABLE		0x00000001
#define L1_TLB_SYSTEM_ACCESS	0x00000018	/* mode 3 */
#define L1_TLB_UNMAPPED_ACCESS	0x00000020
#define L1_TLB_ADVANCED_MODEL	0x00000040
#define L1_TLB_MTYPE		0x00003800
#define L1_TLB_MTYPE_UC		(3u << 11)
#define L2_ENABLE		0x00000001
#define L2_FRAGMENT		0x00000002
#define L2_PDE0_TAG_MODE	0x00000100
#define L2_DEFAULT_PAGE_OUT	0x00000800
#define L2_PDE_FAULT_CLASS	0x00040000
#define L2_CTX1_IDENTITY_MODE	0x00180000
#define L2_IDENTITY_FRAG	0x03e00000
#define L2_CNTL2_INV_L1_TLBS	0x00000001
#define L2_CNTL2_INV_L2_CACHE	0x00000002
#define L2_CNTL3_DEFAULT	0x80100007
#define L2_CNTL3_BANK_SELECT	0x0000003f
#define L2_CNTL3_BIGK_FRAG	0x000f8000
#define L2_CNTL4_DEFAULT	0x000000c1
#define L2_CNTL4_PDE_PHYS	0x00000040
#define L2_CNTL4_PTE_PHYS	0x00000080
#define L2_CNTL5_DEFAULT	0x00003fe0
#define L2_CNTL5_SMALLK_FRAG	0x0000001f
#define FAULT_CNTL2_PTE_READ_RETRY 0x00040000
#define FAULT_CNTL2_RETRY_INT	0x00080000
#define FAULT_CNTL_DEFAULTS	0x00001ffc	/* RANGE..EXECUTE _ENABLE_DEFAULT */
#define CTX_ENABLE		0x00000001
#define CTX_DEPTH		0x00000006
#define CTX_RETRY_PERM		0x00000080
#define CTX_FAULT_INTERRUPTS	0x002a8a00	/* *_FAULT_ENABLE_INTERRUPT */
#define FAULT_STATUS_VMID(s)	(((s) >> 20) & 0xf)
#define FAULT_STATUS_CID(s)	(((s) >> 9) & 0x1ff)
#define FAULT_STATUS_RW(s)	(((s) >> 18) & 1)
#define INV_L2_PTES		0x00080000
#define INV_L2_PDE0		0x00100000
#define INV_L2_PDE1		0x00200000
#define INV_L2_PDE2		0x00400000
#define INV_L1_PTES		0x00800000
#define INV_REQ(vmid)		((1u << (vmid)) | INV_L2_PTES | INV_L2_PDE0 | \
				    INV_L2_PDE1 | INV_L2_PDE2 | INV_L1_PTES)
/*
 * GFXHUB's invalidation engines, one owner each (amdgpu_gmc.c): 2 and 3 are the
 * firmware's, 17 is hub_flush_both's (under inv_mtx, by the KIQ or by
 * registers), and a ring that flushes for itself has its own. Two owners on one
 * engine left a hub never acking again. 0 is free.
 */
#define INV_ENG_SDMA		1	/* kept for SDMA0, which does not flush yet */
#define INV_ENG_GFX		4	/* the one graphics ring */
#define INV_ENG_COMPUTE		5	/* to 16: pipes 1 to 3, queues 0 to 3 */
#define INV_ENG_GART		17
CTASSERT(INV_ENG_COMPUTE + (RDNA2_HQ_PIPES - 1) * RDNA2_HQ_QUEUES ==
    INV_ENG_GART);
#define NUM_CTX			16

struct hub_gen {
	const char *name;
	bool	gc;		/* GC's registers, else MMHUB's */
	uint8_t	major, minor, seg;
	uint32_t sys_low, sys_high, sys_def_lsb, sys_def_msb, agp_base,
	    agp_bot, agp_top, l1_tlb;
	uint32_t fault_def_lo, fault_def_hi, fault_cntl, fault_cntl2,
	    fault_status, fault_addr_lo, fault_addr_hi;
	uint32_t l2_cntl, l2_cntl2, l2_cntl3, l2_cntl4, l2_cntl5, l2_status;
	uint32_t ctx0_cntl, ctx0_base_lo, ctx0_start_lo, ctx0_end_lo;
	uint32_t ctx_addr_distance;
	uint32_t id_low_lo, id_off_lo;
	uint32_t inv_sem, inv_req, inv_ack, inv_range_lo;
	uint32_t eng_distance, eng_addr_distance;
	bool	retry_int, use_sem;
};

static const struct hub_gen hub_gens[] = {
	{
		/* gfxhub_v2_1.c, gc_10_3_0_offset.h, segment 0 */
		.name = "GFXHUB 2.1", .gc = true, .major = 10, .minor = 3,
		.seg = 0,
		.sys_low = 0x1701, .sys_high = 0x1702, .sys_def_lsb = 0x16e8,
		.sys_def_msb = 0x16e9, .agp_base = 0x1700, .agp_bot = 0x16ff,
		.agp_top = 0x16fe, .l1_tlb = 0x1703,
		.fault_def_lo = 0x15cb, .fault_def_hi = 0x15cc,
		.fault_cntl = 0x15c4, .fault_cntl2 = 0x15c5,
		.fault_status = 0x15c8, .fault_addr_lo = 0x15c9,
		.fault_addr_hi = 0x15ca,
		.l2_cntl = 0x15bc, .l2_cntl2 = 0x15bd, .l2_cntl3 = 0x15be,
		.l2_cntl4 = 0x15d4, .l2_cntl5 = 0x15dc, .l2_status = 0x15bf,
		.ctx0_cntl = 0x15fc, .ctx0_base_lo = 0x1667,
		.ctx0_start_lo = 0x1687, .ctx0_end_lo = 0x16a7,
		.ctx_addr_distance = 2,
		.id_low_lo = 0x15ce, .id_off_lo = 0x15d2,
		.inv_sem = 0x160d, .inv_req = 0x161f, .inv_ack = 0x1631,
		.inv_range_lo = 0x1643, .eng_distance = 1,
		.eng_addr_distance = 2, .retry_int = true, .use_sem = false,
	},
	{
		/* mmhub_v2_3.c, mmhub_2_3_0_offset.h, segment 1 */
		.name = "MMHUB 2.3", .gc = false, .major = 2, .minor = 3,
		.seg = 1,
		.sys_low = 0x08f1, .sys_high = 0x08f2, .sys_def_lsb = 0x08d8,
		.sys_def_msb = 0x08d9, .agp_base = 0x08f0, .agp_bot = 0x08ef,
		.agp_top = 0x08ee, .l1_tlb = 0x08f3,
		.fault_def_lo = 0x070f, .fault_def_hi = 0x0710,
		.fault_cntl = 0x0708, .fault_cntl2 = 0x0709,
		.fault_status = 0x070c, .fault_addr_lo = 0x070d,
		.fault_addr_hi = 0x070e,
		.l2_cntl = 0x0700, .l2_cntl2 = 0x0701, .l2_cntl3 = 0x0702,
		.l2_cntl4 = 0x0718, .l2_cntl5 = 0x0720, .l2_status = 0x0703,
		.ctx0_cntl = 0x0740, .ctx0_base_lo = 0x0940,
		.ctx0_start_lo = 0x0942, .ctx0_end_lo = 0x0944,
		.ctx_addr_distance = 8,
		.id_low_lo = 0x0712, .id_off_lo = 0x0716,
		.inv_sem = 0x0a00, .inv_req = 0x0a01, .inv_ack = 0x0a02,
		.inv_range_lo = 0x0a03, .eng_distance = 8,
		.eng_addr_distance = 8, .retry_int = false, .use_sem = true,
	},
};

struct hub {
	struct rdna2_softc *sc;
	const struct hub_gen *g;
	bus_size_t base;	/* byte offset of the hub's segment in BAR5 */
	bool gc;		/* GFXHUB: its registers are GC's */
};

/* MMHUB 2.4 (this APU) uses mmhub_v2_3.c, as amdgpu does. */
static bool
hub_open(struct rdna2_softc *sc, bool gc, struct hub *h)
{
	const struct rdna2_ip_ver *ip = gc ? &sc->ip.gc : &sc->ip.mmhub;
	const struct hub_gen *g = gc ? &hub_gens[0] : &hub_gens[1];
	uint32_t top;

	if (!ip->present || ip->nbase <= g->seg)
		return (false);
	if (gc ? !(ip->major == 10 && ip->minor == 3) :
	    !(ip->major == 2 && (ip->minor == 3 || ip->minor == 4)))
		return (false);
	h->sc = sc;
	h->g = g;
	h->gc = gc;
	h->base = (bus_size_t)ip->base[g->seg] * 4;
	/* Highest register: engine 17's range or context 15's end. */
	top = MAX(g->inv_range_lo + 17 * g->eng_addr_distance + 1,
	    g->ctx0_end_lo + 15 * g->ctx_addr_distance + 1);
	return (h->base + ((bus_size_t)top + 1) * 4 <= rman_get_size(sc->regs));
}

static uint32_t
hr(struct hub *h, uint32_t dw)
{
	const bus_size_t off = h->base + (bus_size_t)dw * 4;

	return (h->gc ? rdna2_gfx_rreg(h->sc, off) : rdna2_rreg(h->sc, off));
}

static void
hw(struct hub *h, uint32_t dw, uint32_t v)
{
	const bus_size_t off = h->base + (bus_size_t)dw * 4;

	if (h->gc)
		rdna2_gfx_wreg(h->sc, off, v);
	else
		rdna2_wreg(h->sc, off, v);
}

static void
hrmw(struct hub *h, uint32_t dw, uint32_t clr, uint32_t set)
{
	hw(h, dw, (hr(h, dw) & ~clr) | set);
}

/* gfxhub_v2_1_gart_enable / mmhub_v2_3_gart_enable. */
static void
hub_enable(struct hub *h)
{
	struct rdna2_softc *sc = h->sc;
	const struct hub_gen *g = h->g;
	uint64_t v;
	u_int i;

	/* GART aperture: context 0, depth 0. */
	hw(h, g->ctx0_base_lo, (uint32_t)sc->gart_pd);
	hw(h, g->ctx0_base_lo + 1, (uint32_t)(sc->gart_pd >> 32));
	hw(h, g->ctx0_start_lo, (uint32_t)(sc->gart_start >> 12));
	hw(h, g->ctx0_start_lo + 1, (uint32_t)(sc->gart_start >> 44));
	hw(h, g->ctx0_end_lo, (uint32_t)(sc->gart_end >> 12));
	hw(h, g->ctx0_end_lo + 1, (uint32_t)(sc->gart_end >> 44));

	/* System aperture: AGP off (bot > top), the carve-out only. */
	hw(h, g->agp_base, 0);
	hw(h, g->agp_bot, (uint32_t)(0xffffffffffffull >> 24));
	hw(h, g->agp_top, 0);
	hw(h, g->sys_low, (uint32_t)(sc->fb_mc >> 18));
	hw(h, g->sys_high, (uint32_t)(sc->fb_end >> 18));
	v = sc->fb_pa + SCRATCH_OFF;	/* amdgpu_gmc_vram_mc2pa */
	hw(h, g->sys_def_lsb, (uint32_t)(v >> 12));
	hw(h, g->sys_def_msb, (uint32_t)(v >> 44));
	hw(h, g->fault_def_lo, (uint32_t)(sc->dummy_pa >> 12));
	hw(h, g->fault_def_hi, (uint32_t)(sc->dummy_pa >> 44));
	hrmw(h, g->fault_cntl2, 0, FAULT_CNTL2_PTE_READ_RETRY |
	    (g->retry_int ? FAULT_CNTL2_RETRY_INT : 0));

	/* L1 TLB: on, system access mode 3, advanced driver model, UC. */
	hrmw(h, g->l1_tlb, L1_TLB_SYSTEM_ACCESS | L1_TLB_UNMAPPED_ACCESS |
	    L1_TLB_MTYPE, L1_TLB_ENABLE | L1_TLB_SYSTEM_ACCESS |
	    L1_TLB_ADVANCED_MODEL | L1_TLB_MTYPE_UC);

	/* L2 (init_cache_regs, translate_further off). */
	hrmw(h, g->l2_cntl, L2_FRAGMENT | L2_PDE0_TAG_MODE |
	    L2_PDE_FAULT_CLASS | L2_CTX1_IDENTITY_MODE | L2_IDENTITY_FRAG,
	    L2_ENABLE | L2_DEFAULT_PAGE_OUT | (1u << 19));
	hrmw(h, g->l2_cntl2, 0, L2_CNTL2_INV_L1_TLBS | L2_CNTL2_INV_L2_CACHE);
	hw(h, g->l2_cntl3, (L2_CNTL3_DEFAULT & ~(L2_CNTL3_BANK_SELECT |
	    L2_CNTL3_BIGK_FRAG)) | 9u | (6u << 15));
	hw(h, g->l2_cntl4, L2_CNTL4_DEFAULT & ~(L2_CNTL4_PDE_PHYS |
	    L2_CNTL4_PTE_PHYS));
	hw(h, g->l2_cntl5, L2_CNTL5_DEFAULT & ~L2_CNTL5_SMALLK_FRAG);

	/*
	 * System domain: context 0 on, depth 0, no retry; its faults raise
	 * an interrupt (gmc_v10_0_vm_fault_interrupt_state covers 0-15).
	 */
	hrmw(h, g->ctx0_cntl, CTX_DEPTH | CTX_RETRY_PERM,
	    CTX_ENABLE | CTX_FAULT_INTERRUPTS);
	/* Contexts 1-15 off until a VM is bound (stage 5). */
	for (i = 1; i < NUM_CTX; i++)
		hrmw(h, g->ctx0_cntl + i, CTX_ENABLE, 0);

	/* Identity aperture off. */
	hw(h, g->id_low_lo, 0xffffffff);
	hw(h, g->id_low_lo + 1, 0x0000000f);
	hw(h, g->id_low_lo + 2, 0);
	hw(h, g->id_low_lo + 3, 0);
	hw(h, g->id_off_lo, 0);
	hw(h, g->id_off_lo + 1, 0);

	/* Every invalidation engine covers the whole range. */
	for (i = 0; i < 18; i++) {
		hw(h, g->inv_range_lo + i * g->eng_addr_distance, 0xffffffff);
		hw(h, g->inv_range_lo + i * g->eng_addr_distance + 1, 0x1f);
	}

	/* Faults go to the default page; clear any status left over. */
	hrmw(h, g->fault_cntl, 0, FAULT_CNTL_DEFAULTS | 1u);
}

static void
hub_disable(struct hub *h)
{
	u_int c;

	for (c = 0; c < NUM_CTX; c++)
		hrmw(h, h->g->ctx0_cntl + c, CTX_ENABLE | CTX_FAULT_INTERRUPTS,
		    0);
	hrmw(h, h->g->l1_tlb, L1_TLB_ENABLE | L1_TLB_ADVANCED_MODEL, 0);
	hrmw(h, h->g->l2_cntl, L2_ENABLE, 0);
	hw(h, h->g->l2_cntl3, 0);
}

/*
 * gmc_v10_0_flush_vm_hub on engine 17, VMID `vmid`; MMHUB takes the
 * semaphore around it. Each wait is bounded at 100 ms.
 */
static int
hub_flush(struct hub *h, u_int vmid)
{
	const struct hub_gen *g = h->g;
	uint32_t e = INV_ENG_GART * g->eng_distance;
	int us, err = 0;

	if (g->use_sem) {
		for (us = 0; us < 100000; us++) {
			if (hr(h, g->inv_sem + e) & 1)
				break;
			DELAY(1);
		}
		if (us == 100000)
			return (ETIMEDOUT);
	}
	hw(h, g->inv_req + e, INV_REQ(vmid));
	for (us = 0; us < 100000; us++) {
		if (hr(h, g->inv_ack + e) & (1u << vmid))
			break;
		DELAY(1);
	}
	if (us == 100000)
		err = ETIMEDOUT;
	if (g->use_sem)
		hw(h, g->inv_sem + e, 0);
	return (err);
}

static void
hub_report(struct hub *h, const char *when)
{
	const struct hub_gen *g = h->g;
	uint32_t st = hr(h, g->fault_status);

	device_printf(h->sc->dev, "gmc: %s %s: CONTEXT0_CNTL %#x, PT base "
	    "%#x%08x, L1_TLB %#x, L2_CNTL %#x, L2_STATUS %#x; fault status "
	    "%#x (vmid %u, client %#x, %s) at page %#x%08x\n", g->name, when,
	    hr(h, g->ctx0_cntl), hr(h, g->ctx0_base_lo + 1),
	    hr(h, g->ctx0_base_lo), hr(h, g->l1_tlb), hr(h, g->l2_cntl),
	    hr(h, g->l2_status), st, FAULT_STATUS_VMID(st),
	    FAULT_STATUS_CID(st), FAULT_STATUS_RW(st) ? "write" : "read",
	    hr(h, g->fault_addr_hi), hr(h, g->fault_addr_lo));
}

void
rdna2_gmc_report(struct rdna2_softc *sc, const char *when)
{
	struct hub h;

	if (hub_open(sc, false, &h))
		hub_report(&h, when);
	if (hub_open(sc, true, &h))
		hub_report(&h, when);
}

/* Unlatch both hubs' fault status (gmc_v10_0_process_interrupt). */
void
rdna2_gmc_fault_clear(struct rdna2_softc *sc)
{
	struct hub h;
	int gc;

	for (gc = 0; gc < 2; gc++)
		if (hub_open(sc, gc, &h))
			hrmw(&h, h.g->fault_cntl, 0, 1);
}

/* The same for GFXHUB alone. */
void
rdna2_gfxhub_fault_clear(struct rdna2_softc *sc)
{
	struct hub h;

	if (hub_open(sc, true, &h))
		hrmw(&h, h.g->fault_cntl, 0, 1);
}

/* GFXHUB's protection fault status, and the faulting address in bytes. */
uint32_t
rdna2_gfxhub_fault(struct rdna2_softc *sc, uint64_t *page)
{
	struct hub h;

	*page = 0;
	if (!hub_open(sc, true, &h))
		return (0);
	*page = (((uint64_t)hr(&h, h.g->fault_addr_hi) << 32) |
	    hr(&h, h.g->fault_addr_lo)) << 12;
	return (hr(&h, h.g->fault_status));
}

/*
 * Context `vmid` (1-15) on both hubs (gfxhub_v2_1_setup_vmid_config): four
 * levels, block size 9, no retry, faults to the default page and to IH.
 * pd 0 turns the context off.
 */
#define CTX_DEPTH_4LEVEL	(3u << 1)
#define CTX_FAULT_DEFAULTS	0x00555400	/* *_FAULT_ENABLE_DEFAULT */
void
rdna2_hub_ctx_set(struct rdna2_softc *sc, u_int vmid, uint64_t pd,
    uint64_t last_pfn)
{
	struct hub h;
	int gc;

	if (vmid == 0 || vmid >= NUM_CTX)
		return;
	for (gc = 0; gc < 2; gc++) {
		if (!hub_open(sc, gc, &h))
			continue;
		if (pd == 0) {
			hw(&h, h.g->ctx0_cntl + vmid, 0);
			continue;
		}
		hw(&h, h.g->ctx0_base_lo + vmid * h.g->ctx_addr_distance,
		    (uint32_t)pd);
		hw(&h, h.g->ctx0_base_lo + vmid * h.g->ctx_addr_distance + 1,
		    (uint32_t)(pd >> 32));
		hw(&h, h.g->ctx0_start_lo + vmid * h.g->ctx_addr_distance, 0);
		hw(&h, h.g->ctx0_start_lo + vmid * h.g->ctx_addr_distance + 1,
		    0);
		hw(&h, h.g->ctx0_end_lo + vmid * h.g->ctx_addr_distance,
		    (uint32_t)last_pfn);
		hw(&h, h.g->ctx0_end_lo + vmid * h.g->ctx_addr_distance + 1,
		    (uint32_t)(last_pfn >> 32));
		hw(&h, h.g->ctx0_cntl + vmid, CTX_ENABLE | CTX_DEPTH_4LEVEL |
		    CTX_FAULT_DEFAULTS | CTX_FAULT_INTERRUPTS);
	}
}

/*
 * Flush one VMID's TLBs on both hubs, HDP first: the tables were written through
 * BAR0. One flush at a time (inv_mtx): two interleaved on one engine left the
 * R9700's GFXHUB never acking again (amdgpu's gmc.invalidate_lock).
 *
 * GFXHUB is flushed by the KIQ once that runs, as amdgpu does for GFXOFF
 * (gmc_v10_0_flush_gpu_tlb). By registers only before there is a KIQ and while a
 * GPU reset is owed or running; the caller holds GFX on in both. A KIQ that does
 * not answer has failed this flush: registers are not tried after it, for its
 * request may still be on engine 17.
 *
 * Once a flush times out the hub is taken as wedged and every later flush fails
 * at once with EIO, until the GPU reset the client node's service task then does
 * (rdna2_recover.c), or the one at detach. Until then nothing the VMID could
 * reach may be freed.
 */
static int
hub_flush_both(struct rdna2_softc *sc, u_int vmid)
{
	struct rdna2_hq *k = NULL;
	struct hub h;
	sbintime_t t0;
	uint32_t seq = 0, ref = 1u << vmid;
	bool lost = false, gc;
	int err = 0, kerr = ENXIO;
	u_int us;

	mtx_assert(&sc->hq_mtx, MA_NOTOWNED);
	mtx_lock(&sc->hq_mtx);
	mtx_lock(&sc->inv_mtx);
	if (sc->hub_wedged) {
		mtx_unlock(&sc->inv_mtx);
		mtx_unlock(&sc->hq_mtx);
		return (EIO);
	}
	rdna2_hdp_flush(sc);
	sc->vmid_tlb[vmid] = ++sc->tlb_seq;
	t0 = sbinuptime();
	gc = hub_open(sc, true, &h);
	if (gc) {
		const uint32_t r = (uint32_t)(h.base / 4) + INV_ENG_GART *
		    h.g->eng_distance;

		if (vmid != 0 && sc->kiq != NULL &&
		    (sc->inject & RDNA2_INJECT_KIQ_FLUSH_LOST) != 0) {
			atomic_clear_int(&sc->inject, RDNA2_INJECT_KIQ_FLUSH_LOST);
			ref = 1u << 31;		/* no VMID's */
			lost = true;
		}
		kerr = rdna2_kiq_req_ack(sc, r + h.g->inv_req, r + h.g->inv_ack,
		    INV_REQ(vmid), ref, &k, &seq);
	}
	mtx_unlock(&sc->hq_mtx);
	if (lost)
		device_printf(sc->dev, "gmc: inject: a flush through the KIQ "
		    "waits for no VMID's ack (%d)\n", kerr);
	if (kerr == 0) {
		while (!rdna2_hq_done(k, seq) && kerr == 0) {
			if (sbinuptime() - t0 > 100 * SBT_1MS)
				kerr = ETIMEDOUT;
			DELAY(1);
		}
		us = (u_int)((sbinuptime() - t0) / SBT_1US);
		sc->flush_us_max = MAX(sc->flush_us_max, us);
		sc->flush_kiq++;
	} else if (kerr == ENXIO && gc) {
		kerr = hub_flush(&h, vmid);
		sc->flush_reg++;
	} else if (!gc) {
		/* No GFXHUB of a kind we know: then no client runs either. */
		KASSERT(!sc->gfx_offer && !sc->mec_on,
		    ("rdna2: a flush without GFXHUB while the CP runs"));
		sc->flush_nohub++;
		kerr = 0;
	}
	if (kerr != 0)
		err = ETIMEDOUT;
	if (hub_open(sc, false, &h) && hub_flush(&h, vmid) != 0)
		err = ETIMEDOUT;
	if (vmid != 0 && (sc->inject & RDNA2_INJECT_HUB_WEDGE) != 0) {
		atomic_clear_int(&sc->inject, RDNA2_INJECT_HUB_WEDGE);
		err = ETIMEDOUT;
		device_printf(sc->dev, "gmc: inject: this flush times out\n");
	}
	if (err != 0) {
		sc->hub_wedged = true;
		device_printf(sc->dev, "gmc: TLB flush of VMID %u timed out%s; "
		    "the hub is wedged: client work is refused until a "
		    "GPU reset\n", vmid, k != NULL && kerr != 0 ?
		    " (the KIQ did not answer)" : "");
		if (hub_open(sc, true, &h))
			hub_report(&h, "at the wedge");
		rdna2_fe_kick(sc, 0);	/* the service task resets GFX */
	}
	mtx_unlock(&sc->inv_mtx);
	return (err);
}

/*
 * What a client's ring needs before a job of `vmid`, or nothing: the VMID's page
 * table base written again and its TLBs flushed by the ring itself, on the
 * ring's own engine (gmc_v10_0_emit_flush_gpu_tlb; the graphics PFP does it, and
 * then waits for the ME). With clock and power gating on, a new graphics queue's
 * first IB was never fetched without it. In the ring, which is the kernel's:
 * an IB of a client may not write these registers (si_privreg). At most
 * RDNA2_VMFLUSH_DW dwords; the caller sets q->tlb_seq once they are written.
 * hq_mtx held.
 */
u_int
rdna2_vmflush_put(struct rdna2_softc *sc, const struct rdna2_hq *q, u_int vmid,
    uint32_t *p)
{
	const struct rdna2_hq *r = q->ring != NULL ? q->ring : q;
	const uint64_t pd = rdna2_vm_pd(sc, vmid);
	struct hub h;
	uint32_t b;
	u_int n = 0, i, eng;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (q->tlb_seq > sc->vmid_tlb[vmid] && q->tlb_seq > sc->wake_tlb)
		return (0);
	if (pd == 0 || (sc->inject & RDNA2_INJECT_NO_RING_FLUSH) != 0 ||
	    !hub_open(sc, true, &h))
		return (0);
	/* rdna2_hq_slot_ok gives no client a queue of pipe 0. */
	KASSERT(r->gfx || (r->pipe >= 1 && r->pipe < RDNA2_HQ_PIPES &&
	    r->queue < RDNA2_HQ_QUEUES), ("rdna2: no engine for pipe %u queue "
	    "%u", r->pipe, r->queue));
	eng = r->gfx ? INV_ENG_GFX : INV_ENG_COMPUTE +
	    (r->pipe - 1) * RDNA2_HQ_QUEUES + r->queue;
	b = (uint32_t)(h.base / 4);
	for (i = 0; i < 2; i++) {
		p[n++] = PACKET3(PACKET3_WRITE_DATA, 3);
		p[n++] = WR_CONFIRM | (r->gfx ? WRITE_DATA_PFP : 0);
		p[n++] = b + h.g->ctx0_base_lo + vmid * h.g->ctx_addr_distance +
		    i;
		p[n++] = 0;
		p[n++] = (uint32_t)(pd >> (32 * i));
	}
	n += rdna2_pkt_reg_req_ack(p + n, b + h.g->inv_req + eng *
	    h.g->eng_distance, b + h.g->inv_ack + eng * h.g->eng_distance,
	    INV_REQ(vmid), 1u << vmid, r->gfx);
	if (r->gfx) {
		p[n++] = PACKET3(PACKET3_PFP_SYNC_ME, 0);
		p[n++] = 0;
	}
	sc->flush_ring++;
	return (n);
}

int
rdna2_hub_flush_vmid(struct rdna2_softc *sc, u_int vmid)
{
	if (vmid >= NUM_CTX)
		return (EINVAL);
	return (hub_flush_both(sc, vmid));
}

int
rdna2_gart_flush(struct rdna2_softc *sc)
{
	return (hub_flush_both(sc, 0));
}

/*
 * One system page into the GART (amdgpu_gart_bind: valid, system, snooped,
 * readable, writeable, plus gmc_v10's UC and executable). The caller
 * flushes afterwards (rdna2_gart_flush).
 */
int
rdna2_gart_map(struct rdna2_softc *sc, uint64_t gart, vm_paddr_t pa)
{
	uint64_t pte;

	if (!sc->gmc_on || gart < sc->gart_start || gart > sc->gart_end ||
	    (gart & PAGE_MASK) != 0 || (pa & PAGE_MASK) != 0)
		return (EINVAL);
	pte = (uint64_t)pa | PTE_VALID | PTE_SYSTEM | PTE_SNOOPED |
	    PTE_READABLE | PTE_WRITEABLE | PTE_EXECUTABLE | PTE_MTYPE_NV10_UC;
	bus_write_8(sc->vram, GART_TABLE_OFF +
	    ((gart - sc->gart_start) >> PAGE_SHIFT) * 8, pte);
	return (0);
}

/* OSSSYS 5.x IH ring 0 (osssys_5_0_0_offset.h, segment 0) and NBIO 7.2. */
#define IH_RB_CNTL		0x0080
#define IH_RB_BASE		0x0081
#define IH_RB_BASE_HI		0x0082
#define IH_RB_RPTR		0x0083
#define IH_RB_WPTR		0x0084
#define IH_RB_WPTR_ADDR_HI	0x0085
#define IH_RB_WPTR_ADDR_LO	0x0086
#define IH_DOORBELL_RPTR	0x0087
#define IH_RB_ENABLE		0x00000001
#define IH_RB_SIZE_SHIFT	1
#define IH_RB_GPU_TS_ENABLE	0x00000080
#define IH_WPTR_WRITEBACK	0x00000100
#define IH_WPTR_OVERFLOW_ENABLE	0x00010000
#define IH_ENABLE_INTR		0x00020000
#define IH_MC_SNOOP		0x00100000
#define IH_RPTR_REARM		0x00200000
#define IH_MC_SPACE_BUS		(1u << 28)
#define IH_WPTR_OVERFLOW_CLEAR	0x80000000
#define IH_WPTR_OFFSET_MASK	0x0003fffc
#define NBIO72_INTERRUPT_CNTL	0x00f1	/* segment 2 */
#define NBIO72_INTERRUPT_CNTL2	0x00f2
#define NBIO_IH_DUMMY_RD_OVERRIDE 0x00000001
#define NBIO_IH_REQ_NONSNOOP_EN	0x00000008
#define RDNA2_IH_SIZE		(64u << 10)	/* 2048 entries of 32 bytes */
#define IH_ENTRY		32

static bool
ih_base(struct rdna2_softc *sc, bus_size_t *b)
{
	const struct rdna2_ip_ver *o = &sc->ip.osssys;

	if (!o->present || o->major != 5 || o->nbase < 1 ||
	    sc->ip.nbif.nbase < 3)
		return (false);
	*b = (bus_size_t)o->base[0] * 4;
	return (*b + (IH_DOORBELL_RPTR + 1) * 4 <= rman_get_size(sc->regs));
}

static int
ih_start(struct rdna2_softc *sc)
{
	bus_size_t b, nb = (bus_size_t)sc->ip.nbif.base[2] * 4;
	uint32_t cntl, ic;
	vm_paddr_t wptr_pa;

	if (!ih_base(sc, &b))
		return (ENOTSUP);
	sc->ih_ring = contigmalloc(RDNA2_IH_SIZE + PAGE_SIZE, M_DEVBUF,
	    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	sc->ih_pa = vtophys(sc->ih_ring);
	sc->ih_rptr = 0;
	wptr_pa = sc->ih_pa + RDNA2_IH_SIZE;

	/* Off first (navi10_ih_toggle_interrupts(false)). */
	rdna2_wreg(sc, b + IH_RB_CNTL * 4, rdna2_rreg(sc, b + IH_RB_CNTL * 4) &
	    ~(IH_RB_ENABLE | IH_ENABLE_INTR));
	/* nbio_v7_2_ih_control: dummy read page, snooped requests. */
	rdna2_wreg(sc, nb + NBIO72_INTERRUPT_CNTL2 * 4,
	    (uint32_t)(sc->dummy_pa >> 8));
	ic = rdna2_rreg(sc, nb + NBIO72_INTERRUPT_CNTL * 4);
	rdna2_wreg(sc, nb + NBIO72_INTERRUPT_CNTL * 4, ic &
	    ~(NBIO_IH_DUMMY_RD_OVERRIDE | NBIO_IH_REQ_NONSNOOP_EN));

	/* navi10_ih_enable_ring for ring 0, by bus address. */
	rdna2_wreg(sc, b + IH_RB_BASE * 4, (uint32_t)(sc->ih_pa >> 8));
	rdna2_wreg(sc, b + IH_RB_BASE_HI * 4, (uint32_t)(sc->ih_pa >> 40) &
	    0xff);
	cntl = IH_MC_SPACE_BUS | IH_WPTR_OVERFLOW_CLEAR |
	    IH_WPTR_OVERFLOW_ENABLE |
	    ((uint32_t)(ffs(RDNA2_IH_SIZE / 4) - 1) << IH_RB_SIZE_SHIFT) |
	    IH_WPTR_WRITEBACK | IH_MC_SNOOP | (sc->msi ? IH_RPTR_REARM : 0);
	rdna2_wreg(sc, b + IH_RB_CNTL * 4, cntl);
	rdna2_wreg(sc, b + IH_RB_WPTR_ADDR_LO * 4, (uint32_t)wptr_pa);
	rdna2_wreg(sc, b + IH_RB_WPTR_ADDR_HI * 4,
	    (uint32_t)(wptr_pa >> 32) & 0xffff);
	rdna2_wreg(sc, b + IH_RB_WPTR * 4, 0);
	rdna2_wreg(sc, b + IH_RB_RPTR * 4, 0);
	rdna2_wreg(sc, b + IH_DOORBELL_RPTR * 4, 0);

	/* On (navi10_ih_toggle_ring_interrupts(true)). */
	cntl |= IH_RB_ENABLE | IH_RB_GPU_TS_ENABLE;
	cntl &= ~IH_WPTR_OVERFLOW_CLEAR;
	rdna2_wreg(sc, b + IH_RB_CNTL * 4, cntl);
	rdna2_wreg(sc, b + IH_RB_CNTL * 4, cntl | IH_WPTR_OVERFLOW_CLEAR);
	rdna2_wreg(sc, b + IH_RB_CNTL * 4, cntl | IH_ENABLE_INTR);
	sc->ih_on = true;
	device_printf(sc->dev, "ih: ring 0 at bus %#jx (%u KiB), wptr "
	    "writeback at %#jx; IH_RB_CNTL %#x\n", (uintmax_t)sc->ih_pa,
	    RDNA2_IH_SIZE >> 10, (uintmax_t)wptr_pa,
	    rdna2_rreg(sc, b + IH_RB_CNTL * 4));
	return (0);
}

static void
ih_stop(struct rdna2_softc *sc)
{
	bus_size_t b;

	if (sc->ih_on && ih_base(sc, &b)) {
		rdna2_wreg(sc, b + IH_RB_CNTL * 4, rdna2_rreg(sc, b +
		    IH_RB_CNTL * 4) & ~(IH_RB_ENABLE | IH_ENABLE_INTR));
		rdna2_wreg(sc, b + IH_RB_RPTR * 4, 0);
		rdna2_wreg(sc, b + IH_RB_WPTR * 4, 0);
	}
	sc->ih_on = false;
}

/*
 * May a fault line be printed? At most 8 a second (none with the inject
 * bit), so a shader that faults on every page cannot flood the console
 * from the interrupt thread. The count of lines held back is printed with
 * the next one that is allowed, and at detach. Called with ih_mtx held.
 */
static bool
fault_line(struct rdna2_softc *sc)
{
	int max = (sc->inject & RDNA2_INJECT_FAULT_QUIET) ? 0 : 8;

	if (!ppsratecheck(&sc->ih_fault_last, &sc->ih_fault_pps, max)) {
		sc->ih_fault_quiet++;
		return (false);
	}
	if (sc->ih_fault_quiet != 0) {
		device_printf(sc->dev, "ih: %u fault lines not shown\n",
		    sc->ih_fault_quiet);
		sc->ih_fault_quiet = 0;
	}
	return (true);
}

/*
 * Print every IH entry since the last drain (navi10_ih_get_wptr /
 * amdgpu_ih_decode_iv_helper layout): client and source id, VMID, and for
 * a VM fault the faulting page (src_data[0] << 12 | src_data[1][3:0] << 44).
 * Returns the number of entries.
 */
int
rdna2_ih_drain(struct rdna2_softc *sc, const char *when)
{
	const uint32_t *ring = sc->ih_ring;
	bus_size_t b;
	uint32_t wptr, reg_wptr, *wb, client, src, faults = 0;
	int n = 0;

	if (!sc->ih_on || !ih_base(sc, &b))
		return (0);
	mtx_lock(&sc->ih_mtx);
	wb = (uint32_t *)((char *)sc->ih_ring + RDNA2_IH_SIZE);
	reg_wptr = rdna2_rreg(sc, b + IH_RB_WPTR * 4);
	wptr = atomic_load_acq_32(wb);
	/* `when` NULL: quiet, except for faults (the client node's path). */
	if (when != NULL)
		device_printf(sc->dev, "ih: %s: wptr writeback %#x, IH_RB_WPTR "
		    "%#x, rptr %#x\n", when, wptr, reg_wptr, sc->ih_rptr);
	if ((wptr & 1) != 0 || (reg_wptr & 1) != 0) {
		/*
		 * navi10_ih_get_wptr: entries were lost. Skip to just past the
		 * write pointer (the oldest entry that is whole) and toggle
		 * WPTR_OVERFLOW_CLEAR, or IH stays in overflow and stops.
		 */
		uint32_t cntl = rdna2_rreg(sc, b + IH_RB_CNTL * 4);

		sc->ih_rptr = ((wptr & IH_WPTR_OFFSET_MASK) + IH_ENTRY) %
		    RDNA2_IH_SIZE;
		rdna2_wreg(sc, b + IH_RB_CNTL * 4, cntl |
		    IH_WPTR_OVERFLOW_CLEAR);
		rdna2_wreg(sc, b + IH_RB_CNTL * 4, cntl &
		    ~IH_WPTR_OVERFLOW_CLEAR);
		sc->ih_overflows++;
		if (fault_line(sc))
			device_printf(sc->dev, "ih: ring overflowed (%u "
			    "times); entries were lost\n", sc->ih_overflows);
		/*
		 * A lost fault entry is not guessed at: a queue whose VM
		 * faulted unseen stops landing fences and is lost to the
		 * hang check instead.
		 */
	}
	wptr &= IH_WPTR_OFFSET_MASK;
	while (sc->ih_rptr != wptr && n < RDNA2_IH_SIZE / IH_ENTRY) {
		const uint32_t *e = &ring[sc->ih_rptr / 4];
		uint64_t page = ((uint64_t)e[4] << 12) |
		    ((uint64_t)(e[5] & 0xf) << 44);

		client = e[0] & 0xff;
		src = (e[0] >> 8) & 0xff;
		if (when != NULL || (client == 0x1b && fault_line(sc)))
			device_printf(sc->dev, "ih:  entry %d: client %#x src "
			    "%#x ring %u vmid %u pasid %#x; data %#x %#x %#x "
			    "%#x (page %#jx)\n", n, client, src,
			    (e[0] >> 16) & 0xff, (e[0] >> 24) & 0xf,
			    e[3] & 0xffff, e[4], e[5], e[6], e[7],
			    (uintmax_t)page);
		sc->ih_entries++;
		if (client == 0x14 && src == 0xb5)
			sc->ih_eops++;	/* GRBM_CP, CP_EOP_INTERRUPT */
		if (client == 0x08 && src == 0xe0) {	/* SDMA0, SDMA_TRAP */
			sc->ih_sdma_traps++;
			rdna2_sdma_trap(sc);
		}
		if (client == 0x1b) {	/* UTCL2: a GPUVM page fault */
			sc->ih_faults++;
			sc->ih_fault_vmid = (e[0] >> 24) & 0xf;
			atomic_add_rel_32(
			    &sc->vmid_faults[sc->ih_fault_vmid], 1);
			sc->ih_fault_page = page;
			faults |= 1u << sc->ih_fault_vmid;
		}
		sc->ih_rptr = (sc->ih_rptr + IH_ENTRY) % RDNA2_IH_SIZE;
		n++;
	}
	rdna2_wreg(sc, b + IH_RB_RPTR * 4, sc->ih_rptr);
	/* Under ih_mtx, so rdna2_fe_stop's fe_on = false orders after it. */
	if (n != 0)
		rdna2_fe_kick(sc, faults);
	mtx_unlock(&sc->ih_mtx);
	return (n);
}

/* IH ring 0's MSI: drain the ring, then wake whoever waits on a fence. */
static void
rdna2_intr(void *arg)
{
	struct rdna2_softc *sc = arg;

	atomic_add_int(&sc->ih_irqs, 1);
	(void)rdna2_ih_drain(sc, sc->fe_on ? NULL : "msi");
	wakeup(__DEVOLATILE(void *, &sc->ih_irqs));
}

/* One MSI-X (or MSI) vector if the platform has it; polling otherwise. */
static void
irq_setup(struct rdna2_softc *sc)
{
	int count = 1, err;

	/* The iGPU offers MSI-X only (4 vectors, table in BAR5). */
	if (!(pci_msix_count(sc->dev) >= 1 &&
	    pci_alloc_msix(sc->dev, &count) == 0) &&
	    !(pci_msi_count(sc->dev) >= 1 &&
	    pci_alloc_msi(sc->dev, &count) == 0)) {
		device_printf(sc->dev, "ih: no MSI-X or MSI; the ring is "
		    "polled\n");
		return;
	}
	sc->irq_rid = 1;
	sc->irq = bus_alloc_resource_any(sc->dev, SYS_RES_IRQ, &sc->irq_rid,
	    RF_ACTIVE);
	if (sc->irq == NULL) {
		pci_release_msi(sc->dev);
		device_printf(sc->dev, "ih: MSI resource refused; polled\n");
		return;
	}
	err = bus_setup_intr(sc->dev, sc->irq, INTR_TYPE_MISC | INTR_MPSAFE,
	    NULL, rdna2_intr, sc, &sc->irq_cookie);
	if (err != 0) {
		bus_release_resource(sc->dev, SYS_RES_IRQ, sc->irq_rid,
		    sc->irq);
		sc->irq = NULL;
		pci_release_msi(sc->dev);
		device_printf(sc->dev, "ih: MSI handler refused (%d); polled\n",
		    err);
		return;
	}
	sc->msi = true;
	device_printf(sc->dev, "ih: interrupt %ju (MSI-X or MSI)\n",
	    (uintmax_t)rman_get_start(sc->irq));
}

static void
irq_teardown(struct rdna2_softc *sc)
{
	if (sc->irq_cookie != NULL)
		bus_teardown_intr(sc->dev, sc->irq, sc->irq_cookie);
	sc->irq_cookie = NULL;
	if (sc->irq != NULL) {
		bus_release_resource(sc->dev, SYS_RES_IRQ, sc->irq_rid,
		    sc->irq);
		pci_release_msi(sc->dev);
	}
	sc->irq = NULL;
	sc->msi = false;
}

/*
 * Stage 3: GART on both hubs, IH ring 0. Needs BAR0 (the PSP stage maps
 * it) and a powered GC (RLC up).
 */
int
rdna2_gmc_start(struct rdna2_softc *sc)
{
	struct hub mm, gfx;
	uint32_t top;
	int err;

	if (sc->vram == NULL || sc->fb_mc == 0)
		return (ENXIO);
	if (!hub_open(sc, false, &mm) || !hub_open(sc, true, &gfx)) {
		device_printf(sc->dev, "gmc: no hub table for GC %u.%u / MMHUB "
		    "%u.%u\n", sc->ip.gc.major, sc->ip.gc.minor,
		    sc->ip.mmhub.major, sc->ip.mmhub.minor);
		return (ENOTSUP);
	}
	if (rman_get_size(sc->vram) < GMC_LAYOUT_END)
		return (ENXIO);
	top = hr(&mm, 0x08ed) & 0x00ffffff;	/* MMMC_VM_FB_LOCATION_TOP */
	sc->fb_end = ((uint64_t)top << 24) | 0xffffff;
	if (sc->fb_end <= sc->fb_mc || sc->fb_mc < RDNA2_GART_SIZE ||
	    sc->fb_pa == 0) {
		device_printf(sc->dev, "gmc: carve-out MC %#jx-%#jx (PA %#jx) "
		    "unusable\n", (uintmax_t)sc->fb_mc, (uintmax_t)sc->fb_end,
		    (uintmax_t)sc->fb_pa);
		return (ENXIO);
	}
	/* amdgpu_gmc_gart_location: below the carve-out, at 0. */
	sc->gart_start = 0;
	sc->gart_end = RDNA2_GART_SIZE - 1;
	/* gmc_v10_0_get_vm_pde: a VRAM table by physical address, valid. */
	sc->gart_pd = (sc->fb_pa + GART_TABLE_OFF) | PTE_VALID;

	sc->dummy = contigmalloc(PAGE_SIZE, M_DEVBUF, M_WAITOK | M_ZERO, 0,
	    ~(vm_paddr_t)0, PAGE_SIZE, 0);
	sc->dummy_pa = vtophys(sc->dummy);
	bus_set_region_4(sc->vram, GART_TABLE_OFF, 0, GART_TABLE_SIZE / 4);
	bus_set_region_4(sc->vram, SCRATCH_OFF, 0, PAGE_SIZE / 4);
	rdna2_hdp_flush(sc);

	device_printf(sc->dev, "gmc: carve-out MC %#jx-%#jx at PA %#jx; GART "
	    "%ju MiB at MC %#jx, table at PA %#jx; dummy page %#jx\n",
	    (uintmax_t)sc->fb_mc, (uintmax_t)sc->fb_end, (uintmax_t)sc->fb_pa,
	    (uintmax_t)(RDNA2_GART_SIZE >> 20), (uintmax_t)sc->gart_start,
	    (uintmax_t)(sc->fb_pa + GART_TABLE_OFF),
	    (uintmax_t)sc->dummy_pa);
	hub_report(&mm, "before");
	hub_report(&gfx, "before");
	hub_enable(&mm);
	hub_enable(&gfx);
	sc->gmc_on = true;
	err = rdna2_gart_flush(sc);
	hub_report(&mm, "after");
	hub_report(&gfx, "after");
	device_printf(sc->dev, "gmc: TLB flush on both hubs: %s\n",
	    err == 0 ? "acked" : "NO ACK");
	if (err != 0)
		return (err);

	pci_enable_busmaster(sc->dev);
	sc->busmaster = true;
	irq_setup(sc);
	err = ih_start(sc);
	if (err == 0)
		(void)rdna2_ih_drain(sc, "after enable");
	return (err);
}

/*
 * After a GFX mode-2 reset, which resets GFXHUB with GC: GART on GFXHUB
 * again, as sienna_cichlid_mode2_restore_ip does (gfxhub gart_enable).
 * MMHUB kept running. The wedge mark goes: the reset is what clears it.
 * The caller restores the client VMIDs (rdna2_vm_restore).
 */
int
rdna2_gfxhub_restore(struct rdna2_softc *sc)
{
	struct hub h;

	if (!sc->gmc_on || !hub_open(sc, true, &h))
		return (ENXIO);
	hub_enable(&h);
	mtx_lock(&sc->inv_mtx);
	sc->hub_wedged = false;
	mtx_unlock(&sc->inv_mtx);
	return (rdna2_gart_flush(sc));
}

void
rdna2_gmc_stop(struct rdna2_softc *sc)
{
	struct hub h;

	ih_stop(sc);
	irq_teardown(sc);
	if (sc->ih_fault_quiet != 0)
		device_printf(sc->dev, "ih: %u fault lines not shown\n",
		    sc->ih_fault_quiet);
	sc->ih_fault_quiet = 0;
	if (sc->gmc_on) {
		if (hub_open(sc, true, &h))
			hub_disable(&h);
		if (hub_open(sc, false, &h))
			hub_disable(&h);
		sc->gmc_on = false;
	}
	if (sc->busmaster)
		pci_disable_busmaster(sc->dev);
	sc->busmaster = false;
	/* Bus mastering is off: nothing on the GPU can still write these. */
	if (sc->ih_ring != NULL)
		contigfree(sc->ih_ring, RDNA2_IH_SIZE + PAGE_SIZE, M_DEVBUF);
	sc->ih_ring = NULL;
	if (sc->dummy != NULL)
		contigfree(sc->dummy, PAGE_SIZE, M_DEVBUF);
	sc->dummy = NULL;
}

/*
 * The aperture probe's canaries (sysctl aperture_canary, root): `v` in
 * every word of two carve-out pages only the driver uses, the system
 * aperture's default page (SCRATCH_OFF) and the page after it; 0 puts
 * the zeros back. mc[0..1] are their MC addresses, which a client load
 * must not reach.
 */
int
rdna2_gmc_canary(struct rdna2_softc *sc, uint32_t v, uint64_t *mc)
{
	if (sc->vram == NULL || sc->fb_mc == 0 ||
	    rman_get_size(sc->vram) < GMC_LAYOUT_END + PAGE_SIZE)
		return (ENXIO);
	bus_set_region_4(sc->vram, SCRATCH_OFF, v, PAGE_SIZE / 4);
	bus_set_region_4(sc->vram, GMC_LAYOUT_END, v, PAGE_SIZE / 4);
	bus_barrier(sc->vram, SCRATCH_OFF, 2 * PAGE_SIZE,
	    BUS_SPACE_BARRIER_WRITE);
	rdna2_hdp_flush(sc);
	mc[0] = sc->fb_mc + SCRATCH_OFF;
	mc[1] = sc->fb_mc + GMC_LAYOUT_END;
	return (0);
}

/* The GC hub's system aperture as the registers hold it (MC bytes). */
void
rdna2_gmc_aperture(struct rdna2_softc *sc, uint64_t *lo, uint64_t *hi)
{
	struct hub h;

	*lo = *hi = 0;
	if (!hub_open(sc, true, &h))
		return;
	*lo = (uint64_t)hr(&h, h.g->sys_low) << 18;
	*hi = (uint64_t)hr(&h, h.g->sys_high) << 18 | 0x3ffff;
}

/* VMID `vmid`'s context end on the GC hub (gc) or MMHUB, as the register
 * holds it (a page number; 0 when that hub is not there). */
uint64_t
rdna2_hub_ctx_end(struct rdna2_softc *sc, bool gc, u_int vmid)
{
	struct hub h;

	if (vmid == 0 || vmid >= NUM_CTX || !hub_open(sc, gc, &h))
		return (0);
	return ((uint64_t)hr(&h, h.g->ctx0_end_lo + vmid *
	    h.g->ctx_addr_distance) | (uint64_t)hr(&h, h.g->ctx0_end_lo +
	    vmid * h.g->ctx_addr_distance + 1) << 32);
}
