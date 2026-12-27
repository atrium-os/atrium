/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_ce.c — the constant engine's RAM, zeroed in every new graphics ring's
 * preamble. The engine runs beside the ME, and nothing of ours uses it, but a
 * client's IB can write its RAM and read it, and the RAM outlives the queue:
 * without this the next owner could read it. The engine can't be left halted
 * instead: the CP then does not read the ring at all.
 *
 * Not covered: gfx_share (off by default), where owners share one ring and no
 * new preamble comes between them.
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#include <vm/vm.h>
#include <vm/pmap.h>

/*
 * The constant engine's RAM, the whole 64 KiB this chip reports, written in
 * packets of 2 KiB.
 */
#define CE_GART			0x00640000ull
#define CE_RAM_BYTES		0x10000u
#define CE_CHUNK_DW		512u
#define CE_CHUNKS		(CE_RAM_BYTES / 4 / CE_CHUNK_DW)
#define CE_IB_DW		(CE_CHUNKS * (2 + CE_CHUNK_DW))
#define CE_BYTES		roundup2(CE_IB_DW * 4, PAGE_SIZE)
#define PACKET3_WRITE_CONST_RAM	0x81
CTASSERT(CE_IB_DW % 8 == 0);

/*
 * The constant engine's IB, made with the first graphics queue (at attach),
 * before its preamble, and kept until detach. An error: no graphics queue.
 */
int
rdna2_ce_prepare(struct rdna2_softc *sc)
{
	uint32_t *w;
	u_int i;
	int err = 0;

	if (sc->ce_dw != 0)
		return (0);
	if (sc->ce_page == NULL)
		sc->ce_page = contigmalloc(CE_BYTES, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	w = sc->ce_page;
	for (i = 0; i < CE_CHUNKS; i++, w += 2 + CE_CHUNK_DW) {
		w[0] = PACKET3(PACKET3_WRITE_CONST_RAM, CE_CHUNK_DW);
		w[1] = i * CE_CHUNK_DW * 4;	/* the values are 0 */
	}
	wmb();
	for (i = 0; i < CE_BYTES / PAGE_SIZE && err == 0; i++)
		err = rdna2_gart_map(sc, CE_GART + i * PAGE_SIZE,
		    vtophys((char *)sc->ce_page + i * PAGE_SIZE));
	if (err == 0)
		err = rdna2_gart_flush(sc);
	if (err != 0) {
		device_printf(sc->dev, "hq: the constant engine's IB was "
		    "not mapped (%d)\n", err);
		return (err);
	}
	sc->ce_dw = CE_IB_DW;
	return (0);
}

/*
 * The packet that runs it, into `p`: 4 dwords, or none for the control. The
 * engine reads the ring in order and by itself, so it is after every IB of the
 * owner before and before every IB of the next; no wait for the ME is needed.
 */
u_int
rdna2_ce_put(struct rdna2_softc *sc, uint32_t *p)
{
	if ((sc->turn_test & RDNA2_TURN_TEST_CE) != 0)
		return (0);
	p[0] = PACKET3(PACKET3_INDIRECT_BUFFER_CNST, 2);
	p[1] = (uint32_t)CE_GART;
	p[2] = 0;
	p[3] = sc->ce_dw;		/* VMID 0 */
	return (4);
}

/* After bus mastering is off. */
void
rdna2_ce_free(struct rdna2_softc *sc)
{
	sc->ce_dw = 0;
	if (sc->ce_page != NULL)
		contigfree(sc->ce_page, CE_BYTES, M_DEVBUF);
	sc->ce_page = NULL;
}
