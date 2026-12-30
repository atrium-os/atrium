/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_gc.h — GC 10.3 register offsets and PM4 encodings shared by the
 * command-processor files (rdna2_cp.c, rdna2_hq.c). Leaf definitions only.
 * Offsets are gc_10_3_0_offset.h's (segment 0 unless noted); packet
 * encodings are nvd.h's (MIT).
 */
#ifndef _RDNA2_GC_H_
#define _RDNA2_GC_H_

#define PACKET3(op, n)		((3u << 30) | (((op) & 0xff) << 8) | \
				    (((n) & 0x3fff) << 16))
#define PACKET3_SHADER_COMPUTE	(1u << 1)
#define PACKET3_DISPATCH_DIRECT	0x15
#define PACKET3_WRITE_DATA	0x37
#define PACKET3_WAIT_REG_MEM	0x3c
#define PACKET3_INDIRECT_BUFFER	0x3f
#define PACKET3_INDIRECT_BUFFER_CNST 0x33	/* the constant engine's */
#define PACKET3_RELEASE_MEM	0x49
#define PACKET3_DMA_DATA	0x50
#define PACKET3_ACQUIRE_MEM	0x58
/*
 * gfx_v10_0_emit_mem_sync's GCR_CNTL (nvd.h PACKET3_ACQUIRE_MEM_GCR_CNTL_*):
 * GLI, GLK, GLV and GL1 invalidated, GLM and GL2 written back and
 * invalidated, over the whole address range.
 */
#define ACQUIRE_MEM_GCR_ALL	((1u << 0) | (1u << 4) | (1u << 5) | \
				    (1u << 7) | (1u << 8) | (1u << 9) | \
				    (1u << 14) | (1u << 15))
#define ACQUIRE_MEM_DW		8
#define PACKET3_SET_SH_REG	0x76
#define SET_SH_REG_START	0x2c00		/* absolute dword offset */
#define WRITE_DATA_DST_MEM	(5u << 8)
#define WR_CONFIRM		(1u << 20)
#define INDIRECT_BUFFER_VALID	(1u << 23)
/* gfx_v10_0_ring_emit_fence's cache actions. */
#define RELEASE_MEM_GCR		((1u << 22) | (1u << 21) | (1u << 13) | \
				    (1u << 12) | (3u << 25))
#define CACHE_FLUSH_AND_INV_TS_EVENT 0x14	/* navi10_enum.h */
#define RELEASE_MEM_DATA32	(1u << 29)
#define RELEASE_MEM_INT_CONFIRM	(2u << 24)	/* after the write lands */

#define GRBM_CNTL		0x0da0
#define GRBM_GFX_CNTL		0x0dc2
#define GRBM_STATUS2		0x0da2
#define GRBM_STATUS		0x0da4
#define GRBM_STATUS_SE0		0x0da5
#define GRBM_STATUS_GUI_ACTIVE	0x80000000
#define SQ_CMD			0x111b
/* SQ_CMD: CMD 3 (kill), MODE 1 (broadcast), CHECK_VMID, VM_ID [31:28]. */
#define SQ_CMD_KILL_VMID(v)	(0x3u | (0x1u << 4) | (1u << 7) | \
				    ((uint32_t)(v) << 28))
#define GRBM_GFX_INDEX		0x2200	/* segment 1 */
#define GRBM_GFX_INDEX_BCAST	0xe0000000u	/* SE, SA, instance */
#define SH_MEM_BASES		0x10aa
#define SH_MEM_CONFIG		0x10ad
/* By GRBM_GFX_CNTL's VMID, as SH_MEM_* are: the trap handler and its data. */
#define SQ_SHADER_TBA_LO	0x10b2
#define SQ_SHADER_TBA_HI	0x10b3
#define SQ_SHADER_TMA_LO	0x10b4
#define SQ_SHADER_TMA_HI	0x10b5
/* What a VMID may reach of GDS (bytes), GWS and OA (gc_10_3_0_offset.h). */
#define GDS_VMID_BASE(v)	(0x20a0 + 2 * (v))
#define GDS_VMID_SIZE(v)	(0x20a1 + 2 * (v))
#define GDS_GWS_VMID(v)		(0x20c0 + (v))
#define GDS_OA_VMID(v)		(0x20d0 + (v))
#define GDS_BYTES		0x10000
/* Segment 1: GDS by its registers, no VMID in it (sysctl gds_word). */
#define GDS_RD_ADDR		0x2400
#define GDS_RD_DATA		0x2401
#define GDS_WR_ADDR		0x2405
#define GDS_WR_DATA		0x2406
/* What counts or traces work: off between owners (rdna2_clean.c). */
#define CP_PERFMON_CNTL		0x3808		/* 0: disabled and reset */
#define RLC_PERFMON_CNTL	0x3cc0
#define RLC_PERFMON_CLK_CNTL	0x3ce4
#define SQ_THREAD_TRACE_BUF0_BASE 0x10e0	/* segment 0; SIZE, BUF1's two next */
#define SQ_THREAD_TRACE_CTRL	0x10e7
#define SQ_THREAD_TRACE_STATUS	0x10e8
#define SQ_THREAD_TRACE_MODE	0x3u
#define CP_CPC_STATUS		0x0e24
#define CP_CPC_BUSY_STAT	0x0e25
#define CP_CPC_STALLED_STAT1	0x0e26
#define CP_MEC1_INSTR_PNTR	0x0f48
#define CP_MEC_CNTL		0x0f55
#define CP_MEC_HALTS		0x50000000	/* ME1_HALT | ME2_HALT */
#define CP_PQ_WPTR_POLL_CNTL	0x1e23
#define CP_PQ_WPTR_POLL_EN	0x80000000
/* Doorbells (gfx_v10_0_kiq_init_register, gc_10_3_0 offset/sh_mask). */
#define CP_MEC_DOORBELL_RANGE_LOWER 0x1dfc
#define CP_MEC_DOORBELL_RANGE_UPPER 0x1dfd
#define CP_PQ_STATUS		0x1e58
#define CP_PQ_STATUS_DOORBELL_ENABLE 0x2
#define HQD_DOORBELL_OFFSET(dw)	((uint32_t)(dw) << 2)	/* dwords */
#define HQD_DOORBELL_EN		0x40000000
#define CP_ME1_PIPE0_INT_CNTL	0x1e25		/* pipes 1-3 follow */
#define TIME_STAMP_INT_ENABLE	0x04000000
#define CP_MQD_BASE_ADDR	0x1fa9
#define CP_MQD_BASE_ADDR_HI	0x1faa
#define CP_HQD_ACTIVE		0x1fab
#define CP_HQD_VMID		0x1fac
#define CP_HQD_PERSISTENT_STATE	0x1fad
#define CP_HQD_QUANTUM		0x1fb0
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
#define CP_HQD_IB_RPTR		0x1fbd
#define CP_HQD_IB_CONTROL	0x1fbe
#define CP_HQD_HQ_STATUS0	0x1fc9
#define CP_HQD_EOP_RPTR		0x1fd1
#define EOP_RPTR_INIT_FETCHER	(1u << 31)
#define CP_HQD_EOP_WPTR		0x1fd2
#define CP_HQD_EOP_EVENTS	0x1fd3
#define CP_HQD_EOP_WPTR_MEM	0x1fdd
#define CP_HQD_IB_BASE_ADDR	0x1fbb
#define CP_HQD_IB_BASE_ADDR_HI	0x1fbc
#define CP_HQD_ERROR		0x1fdc
#define CP_HQD_DEQUEUE_STATUS	0x1fe8
#define CP_HQD_PQ_WPTR_HI	0x1fe0
#define SPI_COMPUTE_QUEUE_RESET	0x1f7b
#define RLC_SAFE_MODE		0x4ca0		/* segment 1 */
#define RLC_CP_SCHEDULERS	0x4ca1		/* segment 1 */
#define GFX10_MEC_HPD_SIZE	2048

/* The graphics pipe (ME/PFP/CE) and its HQD (gfx_v10_0_gfx_mqd_init). */
#define PACKET3_NOP		0x10
#define PACKET3_SET_BASE	0x11
#define CE_PARTITION_BASE	3
#define CP_STAT			0x0f40
#define CP_ME_HEADER_DUMP	0x0f41
#define CP_PFP_HEADER_DUMP	0x0f42
#define CP_STALLED_STAT1	0x0f3d
#define CP_BUSY_STAT		0x0f3f
#define CP_ME_CNTL		0x0f56
#define CP_ME_HALTS		((1u << 24) | (1u << 26) | (1u << 28)) /* CE PFP ME */
#define CP_CE_HALT		(1u << 24)
#define CP_DEVICE_ID		0x1deb
#define CP_RB_DOORBELL_RANGE_LOWER 0x1dfa
#define CP_RB_DOORBELL_RANGE_UPPER 0x1dfb
#define CP_MAX_CONTEXT		0x1e4e
#define CP_GFX_HQD_ACTIVE	0x1e80
#define CP_GFX_HQD_VMID		0x1e81
#define CP_GFX_HQD_QUEUE_PRIORITY 0x1e84
#define CP_GFX_HQD_QUANTUM	0x1e85
#define CP_GFX_HQD_BASE		0x1e86
#define CP_GFX_HQD_BASE_HI	0x1e87
#define CP_GFX_HQD_RPTR		0x1e88
#define CP_GFX_HQD_RPTR_ADDR	0x1e89
#define CP_GFX_HQD_RPTR_ADDR_HI	0x1e8a
#define CP_RB_WPTR_POLL_ADDR_LO	0x1e8b
#define CP_RB_WPTR_POLL_ADDR_HI	0x1e8c
#define CP_RB_DOORBELL_CONTROL	0x1e8d
#define CP_GFX_HQD_CNTL		0x1e8f
#define CP_GFX_HQD_CSMD_RPTR	0x1e90
#define CP_GFX_HQD_WPTR		0x1e91
#define CP_GFX_HQD_WPTR_HI	0x1e92
#define CP_GFX_HQD_DEQUEUE_REQUEST 0x1e93
#define CP_GFX_MQD_CONTROL	0x1e9a
#define RB_DOORBELL_OFFSET(dw)	((uint32_t)(dw) << 2)
#define RB_DOORBELL_EN		(1u << 30)
#define RLC_CSIB_ADDR_LO	0x4ca2		/* segment 1 */
#define RLC_CSIB_ADDR_HI	0x4ca3		/* segment 1 */
#define RLC_CSIB_LENGTH		0x4ca4		/* segment 1, dwords */

/* CP_HQD_DEQUEUE_REQUEST.DEQUEUE_REQ */
#define DEQUEUE_DRAIN		1
#define DEQUEUE_RESET_WAVES	2

static inline uint32_t
gc_r(struct rdna2_softc *sc, uint32_t dw)
{
	return (rdna2_gfx_rreg(sc, ((bus_size_t)sc->ip.gc.base[0] + dw) * 4));
}

static inline void
gc_w(struct rdna2_softc *sc, uint32_t dw, uint32_t v)
{
	rdna2_gfx_wreg(sc, ((bus_size_t)sc->ip.gc.base[0] + dw) * 4, v);
}

/* Segment 1 (RLC). The caller checked sc->ip.gc.nbase >= 2. */
static inline uint32_t
gc1_r(struct rdna2_softc *sc, uint32_t dw)
{
	return (rdna2_gfx_rreg(sc, ((bus_size_t)sc->ip.gc.base[1] + dw) * 4));
}

static inline void
gc1_w(struct rdna2_softc *sc, uint32_t dw, uint32_t v)
{
	rdna2_gfx_wreg(sc, ((bus_size_t)sc->ip.gc.base[1] + dw) * 4, v);
}

/*
 * nv_grbm_select: the HQD / SH_MEM registers that follow are this one's. One
 * selection for the whole GC, so hq_mtx is held from the select to the one
 * that puts it back to 0.
 */
static inline void
grbm_select(struct rdna2_softc *sc, u_int me, u_int pipe, u_int queue,
    u_int vmid)
{
	mtx_assert(&sc->hq_mtx, MA_OWNED);
	/* A queue the MEC does not have selects one it has (queue & 3). */
	KASSERT(pipe < RDNA2_HQ_PIPES && queue < RDNA2_HQ_QUEUES,
	    ("rdna2: select of pipe %u queue %u", pipe, queue));
	gc_w(sc, GRBM_GFX_CNTL, (pipe & 3) | ((me & 3) << 2) |
	    ((vmid & 0xf) << 4) | ((queue & 7) << 8));
}

/* Every client VMID's (rdna2_cp_vmid_init). */
#define SH_MEM_CONFIG_DEFAULT	((3u << 2) | (3u << 14))
#define SH_MEM_BASES_CLIENT	0x60006000

#endif /* !_RDNA2_GC_H_ */
