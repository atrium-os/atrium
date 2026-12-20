/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_cp.c — the first work on the RDNA2 iGPU's command processor, as the
 * stage 3-4 checks (docs/spec/atrium-gpu-amd-rdna2.md): one MEC compute queue
 * set up by registers the way amdgpu sets up its KIQ (gfx_v10_0.c, MIT),
 * in GART pages, running three WRITE_DATA packets:
 *
 *   1. to a mapped GART page    -> the value lands in system memory;
 *   2. to an unmapped GART page -> GCVM reports a write fault for VMID 0 at
 *                                  that page, and IH carries it;
 *   3. two more to the mapped page -> with the fault left out
 *                                  (hw.atrium_rdna2.cp_fault=0, the
 *                                  control) both land; after a fault the
 *                                  queue drops them.
 *
 * In the control run, level 3 adds a RELEASE_MEM fence that raises CP_EOP
 * through IH, and level 4 a shader dispatch ahead of it (cs_store_ids).
 *
 * The legacy gfx ring (CP_RB0) is not used: with PSP-loaded firmware its
 * PFP idles and never takes a CP_RB0_WPTR write (spec §5, stage 3).
 * Offsets are gc_10_3_0_offset.h's (segment 0 unless noted); packet
 * encodings are nvd.h's.
 */
#include "rdna2.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define GRBM_GFX_CNTL		0x0dc2

#define PACKET3(op, n)		((3u << 30) | (((op) & 0xff) << 8) | \
				    (((n) & 0x3fff) << 16))
#define PACKET3_WRITE_DATA	0x37
#define PACKET3_RELEASE_MEM	0x49
/* gfx_v10_0_ring_emit_fence's cache actions (nvd.h). */
#define RELEASE_MEM_GCR		((1u << 22) | (1u << 21) | (1u << 13) | \
				    (1u << 12) | (3u << 25))
#define CACHE_FLUSH_AND_INV_TS_EVENT 0x14	/* navi10_enum.h */
#define RELEASE_MEM_DATA32	(1u << 29)
#define RELEASE_MEM_INT_CONFIRM	(2u << 24)	/* after the write lands */
#define CP_ME1_PIPE0_INT_CNTL	0x1e25
#define TIME_STAMP_INT_ENABLE	0x04000000
#define CP_FENCE		0x100		/* in the data page */
#define CP_FENCE_SEQ		0x00001234

/*
 * Stage 4's dispatch: one group of 64 wave32 threads, each storing
 * 0x600d0000 + its id to out[id]. User SGPRs s[0:1] = out; v0 = thread id.
 * Hand-assembled for gfx1036, encodings checked with llvm-mc -mcpu=gfx1036:
 *   v_lshlrev_b32 v1, 2, v0
 *   v_add_nc_u32 v2, 0x600d0000, v0
 *   global_store_dword v1, v2, s[0:1]
 *   s_waitcnt_vscnt null, 0x0
 *   s_endpgm
 */
static const uint32_t cs_store_ids[] = {
	0x34020082, 0x4a0400ff, 0x600d0000, 0xdc708000, 0x00000201,
	0xbbfd0000, 0xbf810000,
};
#define CS_THREADS		64
#define CS_OUT_BASE		0x600d0000
#define CP_CODE_GART		0x00104000ull	/* 256-byte aligned */
#define CP_OUT_GART		0x00105000ull

#define PACKET3_SET_SH_REG	0x76
#define SET_SH_REG_START	0x2c00		/* absolute dword offset */
#define PACKET3_DISPATCH_DIRECT	0x15
#define PACKET3_SHADER_COMPUTE	(1u << 1)
/* gc_10_3_0_offset.h, segment 0. */
#define COMPUTE_START_X		0x1ba4
#define COMPUTE_NUM_THREAD_X	0x1ba7
#define COMPUTE_PGM_LO		0x1bac
#define COMPUTE_PGM_RSRC1	0x1bb2
#define COMPUTE_PGM_RSRC2	0x1bb3
#define COMPUTE_RESOURCE_LIMITS	0x1bb5
#define COMPUTE_STATIC_THREAD_MGMT_SE0 0x1bb6
#define COMPUTE_TMPRING_SIZE	0x1bb8
#define COMPUTE_PGM_RSRC3	0x1bc8
#define COMPUTE_USER_DATA_0	0x1be0
/* COMPUTE_PGM_RSRC1: VGPRS 0 (8 in wave32), FLOAT_MODE 0xc0, MEM_ORDERED. */
#define CS_RSRC1		((0xc0u << 12) | 0x40000000u)
#define CS_RSRC2		(2u << 1)	/* USER_SGPR 2, TIDIG X only */
/* COMPUTE_DISPATCH_INITIATOR: SHADER_EN, FORCE_START_AT_000, ORDER_MODE,
 * CS_W32_EN. */
#define CS_INITIATOR		(0x1u | 0x4u | 0x40u | 0x8000u)

/*
 * Stage 5a (level 5): two VMs (rdna2_vm.c), each with its own IB, code and
 * out page at the SAME VAs, run from the VMID-0 queue by INDIRECT_BUFFER
 * with the VM's VMID (gfx_v10_0_ring_emit_ib_compute). Each VM's shader
 * stores its own base + id, so a VM that reached the other's pages shows.
 * In the fault run VM B's shader stores to a VA its VM does not map.
 */
#define PACKET3_INDIRECT_BUFFER	0x3f
#define INDIRECT_BUFFER_VALID	(1u << 23)
#define VMT_IB_VA		0x0000000000400000ull
#define VMT_CODE_VA		0x0000000000401000ull
#define VMT_OUT_VA		0x0000000000402000ull
#define VMT_HOLE_VA		0x0000007000000000ull	/* PDB2 entry 14 */
#define VMT_N			2
static const uint32_t vmt_base[VMT_N] = { 0xa0000000, 0xb0000000 };
/* Each VM's pages: IB, code, out. */
struct vmt {
	struct rdna2_vm	vm;
	void		*page[3];
	u_int		ib_dw;
};
static struct vmt vmt[VMT_N];
#define WRITE_DATA_DST_MEM	(5u << 8)
#define WR_CONFIRM		(1u << 20)

/* GART addresses (MC, VMID 0) of the test pages. */
#define CP_RING_GART		0x00100000ull
#define CP_DATA_GART		0x00101000ull
#define CP_HOLE_GART		0x10000000ull	/* inside the GART, unmapped */
#define CP_RING_BYTES		PAGE_SIZE
#define CP_RPTR_WB		0x800		/* in the data page */

static uint32_t
gc_r(struct rdna2_softc *sc, uint32_t dw)
{
	return (rdna2_rreg(sc, ((bus_size_t)sc->ip.gc.base[0] + dw) * 4));
}

static void
gc_w(struct rdna2_softc *sc, uint32_t dw, uint32_t v)
{
	rdna2_wreg(sc, ((bus_size_t)sc->ip.gc.base[0] + dw) * 4, v);
}

static void
emit_write(uint32_t *ring, u_int *w, uint64_t addr, uint32_t v)
{
	ring[(*w)++] = PACKET3(PACKET3_WRITE_DATA, 3);
	ring[(*w)++] = WRITE_DATA_DST_MEM | WR_CONFIRM;	/* engine ME */
	ring[(*w)++] = (uint32_t)addr;
	ring[(*w)++] = (uint32_t)(addr >> 32);
	ring[(*w)++] = v;
}

/* MEC1 (compute), pipe 0, queue 0: the HQD registers, by GRBM_GFX_CNTL. */
#define CP_MEC_CNTL		0x0f55
#define CP_MEC_HALTS		0x50000000	/* ME1_HALT | ME2_HALT */
#define CP_MEC1_INSTR_PNTR	0x0f48
#define CP_CPC_STATUS		0x0e24
#define CP_CPC_BUSY_STAT	0x0e25
#define CP_CPC_STALLED_STAT1	0x0e26
#define CP_PQ_WPTR_POLL_CNTL	0x1e23
#define CP_PQ_WPTR_POLL_EN	0x80000000
#define CP_MQD_BASE_ADDR	0x1fa9
#define CP_MQD_BASE_ADDR_HI	0x1faa
#define CP_HQD_ACTIVE		0x1fab
#define CP_HQD_VMID		0x1fac
#define CP_HQD_PERSISTENT_STATE	0x1fad
#define CP_HQD_PQ_BASE		0x1fb1
#define CP_HQD_PQ_BASE_HI	0x1fb2
#define CP_HQD_PQ_RPTR		0x1fb3
#define CP_HQD_PQ_RPTR_REPORT_ADDR 0x1fb4
#define CP_HQD_PQ_RPTR_REPORT_ADDR_HI 0x1fb5
#define CP_HQD_PQ_WPTR_POLL_ADDR 0x1fb6
#define CP_HQD_PQ_WPTR_POLL_ADDR_HI 0x1fb7
#define CP_HQD_PQ_DOORBELL_CONTROL 0x1fb8
#define CP_HQD_PQ_CONTROL	0x1fba
#define CP_HQD_DEQUEUE_REQUEST	0x1fc1
#define CP_MQD_CONTROL		0x1fcb
#define CP_HQD_EOP_BASE_ADDR	0x1fce
#define CP_HQD_EOP_BASE_ADDR_HI	0x1fcf
#define CP_HQD_EOP_CONTROL	0x1fd0
#define CP_HQD_PQ_WPTR_LO	0x1fdf
#define CP_HQD_PQ_WPTR_HI	0x1fe0
#define RLC_CP_SCHEDULERS	0x4ca1		/* segment 1 */
#define MEC_ME			1
#define MEC_PIPE		0
#define MEC_QUEUE		0
#define GFX10_MEC_HPD_SIZE	2048
#define CP_EOP_GART		0x00102000ull
#define CP_MQD_GART		0x00103000ull
#define CP_WPTR_POLL		0x900		/* in the data page */

/* SET_SH_REG of n consecutive registers from GC segment-0 offset reg. */
static void
emit_sh(struct rdna2_softc *sc, uint32_t *ring, u_int *w, uint32_t reg,
    const uint32_t *v, u_int n)
{
	u_int i;

	ring[(*w)++] = PACKET3(PACKET3_SET_SH_REG, n);
	ring[(*w)++] = sc->ip.gc.base[0] + reg - SET_SH_REG_START;
	for (i = 0; i < n; i++)
		ring[(*w)++] = v[i];
}

/* A dispatch of cs_store_ids at `code` over `out` (addresses in the
 * VMID the packets run under). */
static void
emit_dispatch(struct rdna2_softc *sc, uint32_t *ring, u_int *w, uint64_t code,
    uint64_t out)
{
	const uint32_t pgm[2] = { (uint32_t)(code >> 8),
	    (uint32_t)(code >> 40) };
	const uint32_t rsrc[2] = { CS_RSRC1, CS_RSRC2 };
	const uint32_t zero1[1] = { 0 }, all2[2] = { ~0u, ~0u };
	const uint32_t start[6] = { 0, 0, 0, CS_THREADS, 1, 1 };
	const uint32_t ud[2] = { (uint32_t)out, (uint32_t)(out >> 32) };

	emit_sh(sc, ring, w, COMPUTE_PGM_LO, pgm, 2);
	emit_sh(sc, ring, w, COMPUTE_PGM_RSRC1, rsrc, 2);
	emit_sh(sc, ring, w, COMPUTE_PGM_RSRC3, zero1, 1);
	emit_sh(sc, ring, w, COMPUTE_RESOURCE_LIMITS, zero1, 1);
	emit_sh(sc, ring, w, COMPUTE_STATIC_THREAD_MGMT_SE0, all2, 2);
	emit_sh(sc, ring, w, COMPUTE_TMPRING_SIZE, zero1, 1);
	emit_sh(sc, ring, w, COMPUTE_START_X, start, 6);
	emit_sh(sc, ring, w, COMPUTE_USER_DATA_0, ud, 2);
	ring[(*w)++] = PACKET3(PACKET3_DISPATCH_DIRECT, 3) |
	    PACKET3_SHADER_COMPUTE;
	ring[(*w)++] = 1;
	ring[(*w)++] = 1;
	ring[(*w)++] = 1;
	ring[(*w)++] = CS_INITIATOR;
}

static void
grbm_select(struct rdna2_softc *sc, u_int me, u_int pipe, u_int queue)
{
	gc_w(sc, GRBM_GFX_CNTL, (pipe & 3) | ((me & 3) << 2) |
	    ((queue & 7) << 8));
}

/*
 * A client VMID's shader memory config (gfx_v10_0_init_compute_vmid):
 * 64-bit addressing, unaligned, LDS/scratch apertures at 0x6000'....
 */
#define SH_MEM_BASES		0x10aa
#define SH_MEM_CONFIG		0x10ad
#define SH_MEM_CONFIG_DEFAULT	((3u << 2) | (3u << 14))
#define SH_MEM_BASES_CLIENT	0x60006000
void
rdna2_cp_vmid_init(struct rdna2_softc *sc, u_int vmid)
{
	gc_w(sc, GRBM_GFX_CNTL, (vmid & 0xf) << 4);
	gc_w(sc, SH_MEM_CONFIG, SH_MEM_CONFIG_DEFAULT);
	gc_w(sc, SH_MEM_BASES, SH_MEM_BASES_CLIENT);
	gc_w(sc, GRBM_GFX_CNTL, 0);
}

/* Build both VMs; `fault` points VM B's store at an unmapped VA. */
static int
vmt_setup(struct rdna2_softc *sc, bool fault)
{
	static const uint64_t va[3] = { VMT_IB_VA, VMT_CODE_VA, VMT_OUT_VA };
	static const uint64_t prot[3] = { RDNA2_VM_R | RDNA2_VM_X,
	    RDNA2_VM_R | RDNA2_VM_X, RDNA2_VM_R | RDNA2_VM_W };
	struct vmt *t;
	uint32_t *code, *out;
	u_int k, p, i;
	int err;

	if ((err = rdna2_vm_init(sc)) != 0)
		return (err);
	for (k = 0; k < VMT_N; k++) {
		t = &vmt[k];
		if ((err = rdna2_vm_create(sc, &t->vm)) != 0)
			return (err);
		for (p = 0; p < 3; p++) {
			t->page[p] = contigmalloc(PAGE_SIZE, M_DEVBUF,
			    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
			err = rdna2_vm_map(sc, &t->vm, va[p],
			    vtophys(t->page[p]), prot[p]);
			if (err != 0)
				return (err);
		}
		code = t->page[1];
		memcpy(code, cs_store_ids, sizeof(cs_store_ids));
		code[2] = vmt_base[k];		/* v_add_nc_u32's literal */
		out = t->page[2];
		for (i = 0; i < CS_THREADS; i++)
			out[i] = 0xffffffff;
		t->ib_dw = 0;
		emit_dispatch(sc, t->page[0], &t->ib_dw, VMT_CODE_VA,
		    fault && k == 1 ? VMT_HOLE_VA : VMT_OUT_VA);
		if ((err = rdna2_vm_flush(sc, &t->vm)) != 0)
			return (err);
		device_printf(sc->dev, "vm: VM %c is VMID %u, %u table pages; "
		    "IB, code, out at %#jx %#jx %#jx\n", 'A' + k, t->vm.vmid,
		    t->vm.pages, (uintmax_t)VMT_IB_VA, (uintmax_t)VMT_CODE_VA,
		    (uintmax_t)VMT_OUT_VA);
	}
	wmb();
	return (0);
}

static void
emit_ib(uint32_t *ring, u_int *w, uint64_t va, u_int dw, u_int vmid)
{
	ring[(*w)++] = PACKET3(PACKET3_INDIRECT_BUFFER, 2);
	ring[(*w)++] = (uint32_t)va & 0xfffffffc;
	ring[(*w)++] = (uint32_t)(va >> 32) & 0xffff;
	ring[(*w)++] = INDIRECT_BUFFER_VALID | dw | (vmid << 24);
}

/* How many of VM k's threads stored their value. */
static u_int
vmt_good(u_int k)
{
	const uint32_t *out = vmt[k].page[2];
	u_int i, good = 0;

	for (i = 0; i < CS_THREADS; i++)
		if (out[i] == vmt_base[k] + i)
			good++;
	return (good);
}

static u_int
vmt_untouched(u_int k)
{
	const uint32_t *out = vmt[k].page[2];
	u_int i, n = 0;

	for (i = 0; i < CS_THREADS; i++)
		if (out[i] == 0xffffffff)
			n++;
	return (n);
}

/* After the MEC halted: contexts off, tables and pages back. */
static void
vmt_teardown(struct rdna2_softc *sc, bool free_pages)
{
	u_int k, p;

	for (k = 0; k < VMT_N; k++) {
		if (!free_pages) {
			rdna2_vm_destroy(sc, &vmt[k].vm);
			continue;
		}
		for (p = 0; p < 3; p++) {
			if (vmt[k].page[p] != NULL)
				contigfree(vmt[k].page[p], PAGE_SIZE,
				    M_DEVBUF);
			vmt[k].page[p] = NULL;
		}
	}
	if (!free_pages)
		rdna2_vm_fini(sc);
}

static void
mec_report(struct rdna2_softc *sc, const char *when)
{
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE);
	device_printf(sc->dev, "mec: %s: CP_MEC_CNTL %#x MEC1 ip %#x; CPC "
	    "status %#x busy %#x stalled %#x; HQD active %#x rptr %#x wptr "
	    "%#x PQ_CONTROL %#x\n", when, gc_r(sc, CP_MEC_CNTL),
	    gc_r(sc, CP_MEC1_INSTR_PNTR), gc_r(sc, CP_CPC_STATUS),
	    gc_r(sc, CP_CPC_BUSY_STAT), gc_r(sc, CP_CPC_STALLED_STAT1),
	    gc_r(sc, CP_HQD_ACTIVE), gc_r(sc, CP_HQD_PQ_RPTR),
	    gc_r(sc, CP_HQD_PQ_WPTR_LO), gc_r(sc, CP_HQD_PQ_CONTROL));
	grbm_select(sc, 0, 0, 0);
}

static int
alloc_page(struct rdna2_softc *sc, u_int i, uint64_t gart)
{
	sc->cp_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF, M_WAITOK | M_ZERO,
	    0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	return (rdna2_gart_map(sc, gart, vtophys(sc->cp_page[i])));
}

/*
 * One compute queue set up by registers, as amdgpu sets up its KIQ
 * (gfx_v10_0_kiq_setting, _compute_mqd_init, _kiq_init_register), then
 * MEC un-halted (gfx_v10_0_cp_compute_enable). There is no doorbell: the
 * MEC polls the write pointer from memory (CP_PQ_WPTR_POLL_CNTL.EN).
 */
int
rdna2_cp_test(struct rdna2_softc *sc, int level)
{
	volatile uint32_t *data, *out;
	uint32_t *ring, v;
	bus_size_t g1;
	uint64_t page;
	uint32_t st;
	u_int w = 0, irqs0, eops0, ents0, faults0, nf, want_vmid;
	uint64_t want_page;
	bool fence_ok = true, ok = true, gart_fault, vm_fault, fenced;
	int fault = 1;
	int i, n, err;

	if (!sc->gmc_on || sc->ip.gc.nbase < 2)
		return (ENXIO);
	g1 = (bus_size_t)sc->ip.gc.base[1] * 4;
	if ((err = alloc_page(sc, 0, CP_RING_GART)) != 0 ||
	    (err = alloc_page(sc, 1, CP_DATA_GART)) != 0 ||
	    (err = alloc_page(sc, 2, CP_EOP_GART)) != 0 ||
	    (err = alloc_page(sc, 3, CP_MQD_GART)) != 0 ||
	    (err = alloc_page(sc, 4, CP_CODE_GART)) != 0 ||
	    (err = alloc_page(sc, 5, CP_OUT_GART)) != 0)
		return (err);
	memcpy(sc->cp_page[4], cs_store_ids, sizeof(cs_store_ids));
	out = sc->cp_page[5];
	for (i = 0; i < CS_THREADS; i++)
		out[i] = 0xffffffff;
	ring = sc->cp_page[0];
	data = sc->cp_page[1];
	data[0] = 0xffffffff;
	data[1] = 0xffffffff;
	data[2] = 0xffffffff;
	err = rdna2_gart_flush(sc);
	if (err != 0)
		return (err);

	/*
	 * kenv hw.atrium_rdna2.cp_fault=0 is the control run. Otherwise the
	 * fault is a write to the GART hole (levels 2-4), or VM B's shader
	 * storing to a VA its VM does not map (level 5).
	 */
	TUNABLE_INT_FETCH("hw.atrium_rdna2.cp_fault", &fault);
	gart_fault = fault && level < 5;
	vm_fault = fault && level >= 5;
	if (level >= 5 && (err = vmt_setup(sc, vm_fault)) != 0)
		return (err);

	emit_write(ring, &w, CP_DATA_GART, 0xcafe0042);
	if (gart_fault)
		emit_write(ring, &w, CP_HOLE_GART + 0x40, 0xdead0001);
	emit_write(ring, &w, CP_DATA_GART + 4, 0x600d0003);
	emit_write(ring, &w, CP_DATA_GART + 8, 0x600d0004);
	/* Level 4: a dispatch in VMID 0, over GART pages. */
	if (level >= 4 && !fault)
		emit_dispatch(sc, ring, &w, CP_CODE_GART, CP_OUT_GART);
	/* Level 5: each VM's IB under its own VMID. */
	if (level >= 5)
		for (i = 0; i < VMT_N; i++)
			emit_ib(ring, &w, VMT_IB_VA, vmt[i].ib_dw,
			    vmt[i].vm.vmid);
	/*
	 * Level 3: a fence, as gfx_v10_0_ring_emit_fence writes it, that also
	 * raises CP_EOP; it waits for the dispatches before it.
	 */
	fenced = level >= 3 && !gart_fault;
	if (fenced) {
		ring[w++] = PACKET3(PACKET3_RELEASE_MEM, 6);
		ring[w++] = RELEASE_MEM_GCR | CACHE_FLUSH_AND_INV_TS_EVENT |
		    (5u << 8);
		ring[w++] = RELEASE_MEM_DATA32 | RELEASE_MEM_INT_CONFIRM;
		ring[w++] = (uint32_t)(CP_DATA_GART + CP_FENCE);
		ring[w++] = (uint32_t)((CP_DATA_GART + CP_FENCE) >> 32);
		ring[w++] = CP_FENCE_SEQ;
		ring[w++] = 0;
		ring[w++] = 0;
	}
	wmb();

	/* gfx_v10_0_constants_init: a GRBM read with no answer times out. */
	gc_w(sc, 0x0da0, (gc_r(sc, 0x0da0) & ~0xffu) | 0xff);
	mec_report(sc, "before");

	/* gfx_v10_0_kiq_setting: tell RLC which queue is the KIQ. */
	v = rdna2_rreg(sc, g1 + RLC_CP_SCHEDULERS * 4) & 0xffffff00;
	rdna2_wreg(sc, g1 + RLC_CP_SCHEDULERS * 4, v | (MEC_ME << 5) |
	    (MEC_PIPE << 3) | MEC_QUEUE | 0x80);

	/* gfx_v10_0_kiq_init_register, with the MQD values inline. */
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE);
	gc_w(sc, CP_PQ_WPTR_POLL_CNTL, gc_r(sc, CP_PQ_WPTR_POLL_CNTL) &
	    ~CP_PQ_WPTR_POLL_EN);
	if (gc_r(sc, CP_HQD_ACTIVE) & 1) {
		gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 1);
		for (i = 0; i < 100000 && (gc_r(sc, CP_HQD_ACTIVE) & 1); i++)
			DELAY(1);
		gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 0);
		gc_w(sc, CP_HQD_PQ_RPTR, 0);
	}
	gc_w(sc, CP_HQD_PQ_DOORBELL_CONTROL, 0);
	gc_w(sc, CP_HQD_EOP_BASE_ADDR, (uint32_t)(CP_EOP_GART >> 8));
	gc_w(sc, CP_HQD_EOP_BASE_ADDR_HI, (uint32_t)(CP_EOP_GART >> 40));
	gc_w(sc, CP_HQD_EOP_CONTROL, (gc_r(sc, CP_HQD_EOP_CONTROL) & ~0x3fu) |
	    (uint32_t)(ffs(GFX10_MEC_HPD_SIZE / 4) - 2));
	gc_w(sc, CP_MQD_BASE_ADDR, (uint32_t)CP_MQD_GART & 0xfffffffc);
	gc_w(sc, CP_MQD_BASE_ADDR_HI, (uint32_t)(CP_MQD_GART >> 32));
	gc_w(sc, CP_MQD_CONTROL, gc_r(sc, CP_MQD_CONTROL) & ~0xfu);
	gc_w(sc, CP_HQD_PQ_BASE, (uint32_t)(CP_RING_GART >> 8));
	gc_w(sc, CP_HQD_PQ_BASE_HI, (uint32_t)(CP_RING_GART >> 40));
	v = gc_r(sc, CP_HQD_PQ_CONTROL) & ~(0x3fu | 0x3f00u | 0xf0000000u);
	v |= (uint32_t)(ffs(CP_RING_BYTES / 4) - 2);		/* QUEUE_SIZE */
	v |= (uint32_t)(ffs(PAGE_SIZE / 4) - 2) << 8;	/* RPTR_BLOCK_SIZE */
	v |= 0x10000000 | 0x40000000 | 0x80000000;	/* UNORD, PRIV, KMD */
	gc_w(sc, CP_HQD_PQ_CONTROL, v);
	gc_w(sc, CP_HQD_PQ_RPTR_REPORT_ADDR,
	    (uint32_t)(CP_DATA_GART + CP_RPTR_WB) & 0xfffffffc);
	gc_w(sc, CP_HQD_PQ_RPTR_REPORT_ADDR_HI, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_POLL_ADDR,
	    (uint32_t)(CP_DATA_GART + CP_WPTR_POLL) & 0xfffffffc);
	gc_w(sc, CP_HQD_PQ_WPTR_POLL_ADDR_HI, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_LO, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_HI, 0);
	gc_w(sc, CP_HQD_VMID, 0);
	gc_w(sc, CP_HQD_PERSISTENT_STATE, (gc_r(sc, CP_HQD_PERSISTENT_STATE) &
	    ~0x3ff00u) | (0x53u << 8));
	gc_w(sc, CP_HQD_ACTIVE, 1);
	grbm_select(sc, 0, 0, 0);

	/* gfx_v10_0_set_compute_eop_interrupt_state(1, 0, enable). */
	if (level >= 3)
		gc_w(sc, CP_ME1_PIPE0_INT_CNTL, gc_r(sc, CP_ME1_PIPE0_INT_CNTL) |
		    TIME_STAMP_INT_ENABLE);

	/* gfx_v10_0_cp_compute_enable(true). */
	gc_w(sc, CP_MEC_CNTL, 0);
	sc->cp_on = true;
	DELAY(1000);
	mec_report(sc, "MEC un-halted, queue active");

	/* Submit: write pointer (dwords) to the poll address, then poll on. */
	mtx_lock(&sc->ih_mtx);
	irqs0 = sc->ih_irqs;
	eops0 = sc->ih_eops;
	ents0 = sc->ih_entries;
	faults0 = sc->ih_faults;
	sc->ih_fault_vmid = 0;
	sc->ih_fault_page = 0;
	mtx_unlock(&sc->ih_mtx);
	data[CP_WPTR_POLL / 4] = w;
	wmb();
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE);
	gc_w(sc, CP_HQD_PQ_WPTR_LO, w);
	grbm_select(sc, 0, 0, 0);
	gc_w(sc, CP_PQ_WPTR_POLL_CNTL, gc_r(sc, CP_PQ_WPTR_POLL_CNTL) |
	    CP_PQ_WPTR_POLL_EN);
	for (i = 0; i < 1000; i++) {
		if (data[2] != 0xffffffff)
			break;
		pause("rdna2cp", MAX(1, hz / 1000));
	}
	if (fenced) {
		/* The fence: by MSI if there is one, else poll the ring. */
		for (i = 0; i < 100 && sc->ih_eops == eops0; i++) {
			if (sc->msi)
				tsleep(__DEVOLATILE(void *, &sc->ih_irqs), 0,
				    "rdna2fn", MAX(1, hz / 100));
			else {
				pause("rdna2fn", MAX(1, hz / 100));
				(void)rdna2_ih_drain(sc, "fence poll");
			}
		}
		device_printf(sc->dev, "mec: fence %#x (want %#x); CP_EOP "
		    "entries %u, MSIs %u, %s\n", data[CP_FENCE / 4],
		    CP_FENCE_SEQ, sc->ih_eops - eops0, sc->ih_irqs - irqs0,
		    sc->msi ? "MSI" : "polled");
		fence_ok = data[CP_FENCE / 4] == CP_FENCE_SEQ &&
		    sc->ih_eops != eops0 && (!sc->msi || sc->ih_irqs != irqs0);
	}
	if (level >= 4 && !fault) {
		u_int good = 0, first_bad = CS_THREADS;

		for (i = 0; i < CS_THREADS; i++) {
			if (out[i] == CS_OUT_BASE + (uint32_t)i)
				good++;
			else if (first_bad == CS_THREADS)
				first_bad = i;
		}
		device_printf(sc->dev, "mec: dispatch: %u of %u threads stored "
		    "their id; out[0] %#x out[63] %#x", good, CS_THREADS,
		    out[0], out[CS_THREADS - 1]);
		if (first_bad != CS_THREADS)
			printf(", first wrong out[%u] = %#x", first_bad,
			    out[first_bad]);
		printf("\n");
		ok = ok && good == CS_THREADS;
	}
	if (level >= 5) {
		u_int ga = vmt_good(0), gb = vmt_good(1), ub = vmt_untouched(1);

		device_printf(sc->dev, "vm: VM A (VMID %u): %u of %u threads "
		    "stored %#x + id; VM B (VMID %u): %u stored %#x + id, %u "
		    "untouched\n", vmt[0].vm.vmid, ga, CS_THREADS, vmt_base[0],
		    vmt[1].vm.vmid, gb, vmt_base[1], ub);
		ok = ok && ga == CS_THREADS && (vm_fault ? ub == CS_THREADS :
		    gb == CS_THREADS);
	}
	mec_report(sc, "after submit");
	device_printf(sc->dev, "mec: WRITE_DATA results: %#x %#x %#x (want "
	    "0xcafe0042 0x600d0003 0x600d0004); rptr report %#x (want %#x)\n",
	    data[0], data[1], data[2], data[CP_RPTR_WB / 4], w);
	rdna2_gmc_report(sc, "after the CP test");
	(void)rdna2_ih_drain(sc, "after the CP test");
	n = (int)(sc->ih_entries - ents0);	/* by the handler or the poll */
	st = rdna2_gfxhub_fault(sc, &page);
	/*
	 * After VM B's fault its wave stops (SQ raises source 0xef for that
	 * VMID) and the dispatch never ends, so neither does the fence
	 * behind it: the queue is left for the reset at detach.
	 */
	ok = ok && data[0] == 0xcafe0042 && (fenced && !vm_fault ? fence_ok :
	    true);
	/*
	 * After a GART-hole fault (retry off) the queue drops what follows
	 * (amdgpu then resets it), so the later writes are not checked.
	 */
	if (!gart_fault)
		ok = ok && data[1] == 0x600d0003 && data[2] == 0x600d0004;
	if (!fault)	/* control: nothing faults */
		return (ok && st == 0 ? 0 : EIO);
	/*
	 * The fault: GCVM records a write fault for the right VMID at the
	 * right page, and IH carries it from UTCL2 (client 0x1b).
	 */
	want_vmid = vm_fault ? vmt[1].vm.vmid : 0;
	want_page = vm_fault ? VMT_HOLE_VA : CP_HOLE_GART;
	nf = sc->ih_faults - faults0;
	device_printf(sc->dev, "mec: fault check: GCVM %s at %#jx vmid %u; IH "
	    "%d entries, %u from UTCL2, the last vmid %u page %#jx (want vmid "
	    "%u page %#jx)\n", ((st >> 18) & 1) ? "write" : "read",
	    (uintmax_t)page, (st >> 20) & 0xf, n, nf, sc->ih_fault_vmid,
	    (uintmax_t)sc->ih_fault_page, want_vmid, (uintmax_t)want_page);
	return (ok && st != 0 && ((st >> 18) & 1) &&
	    ((st >> 20) & 0xf) == want_vmid && page == want_page && nf >= 1 &&
	    sc->ih_fault_vmid == want_vmid && sc->ih_fault_page == want_page ?
	    0 : EIO);
}

/* Halt the MEC (before the hubs go and bus mastering stops). */
void
rdna2_cp_stop(struct rdna2_softc *sc)
{
	int i;

	if (!sc->cp_on) {
		vmt_teardown(sc, false);
		return;
	}
	gc_w(sc, CP_PQ_WPTR_POLL_CNTL, gc_r(sc, CP_PQ_WPTR_POLL_CNTL) &
	    ~CP_PQ_WPTR_POLL_EN);
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE);
	if (gc_r(sc, CP_HQD_ACTIVE) & 1) {
		gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 1);
		for (i = 0; i < 100000 && (gc_r(sc, CP_HQD_ACTIVE) & 1); i++)
			DELAY(1);
		gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 0);
	}
	grbm_select(sc, 0, 0, 0);
	gc_w(sc, CP_ME1_PIPE0_INT_CNTL, gc_r(sc, CP_ME1_PIPE0_INT_CNTL) &
	    ~TIME_STAMP_INT_ENABLE);
	gc_w(sc, CP_MEC_CNTL, CP_MEC_HALTS);
	sc->cp_on = false;
	vmt_teardown(sc, false);
}

/* After bus mastering is off. */
void
rdna2_cp_free(struct rdna2_softc *sc)
{
	u_int i;

	vmt_teardown(sc, true);
	for (i = 0; i < nitems(sc->cp_page); i++) {
		if (sc->cp_page[i] != NULL)
			contigfree(sc->cp_page[i], PAGE_SIZE, M_DEVBUF);
		sc->cp_page[i] = NULL;
	}
}
