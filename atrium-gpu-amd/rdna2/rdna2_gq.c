/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_gq.c — the graphics queue check (stage 9b, kenv
 * hw.atrium_rdna2.gfx=1; docs/spec/atrium-gpu-amd-rdna2.md). The queue
 * itself is rdna2_hq.c's (rdna2_hq_create_gfx: ME pipe 0 queue 0, mapped
 * by the KIQ, the clear-state preamble at its start). The check: a
 * WRITE_DATA to a GART page and the fence after it, on that queue; then
 * the queue stops and gives its slot back for clients.
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define GQ_DATA_GART		0x00610000ull
#define GQ_DATA_SEQ		0x6f600d01

static void	*gq_data;
static struct rdna2_hq gq;

int
rdna2_gq_test(struct rdna2_softc *sc, int level)
{
	volatile uint32_t *data;
	uint32_t p[5], seq;
	int err, t0, ms;

	if (!sc->gmc_on || level < 1)
		return (ENXIO);
	if (gq_data == NULL) {
		gq_data = contigmalloc(PAGE_SIZE, M_DEVBUF, M_WAITOK | M_ZERO,
		    0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		if ((err = rdna2_gart_map(sc, GQ_DATA_GART,
		    vtophys(gq_data))) != 0)
			return (err);
	}
	data = gq_data;
	data[0] = 0xffffffff;
	if ((err = rdna2_gart_flush(sc)) != 0)
		return (err);
	if ((err = rdna2_hq_create_gfx(sc, &gq)) != 0) {
		device_printf(sc->dev, "gq: create: %d\n", err);
		return (err);
	}
	p[0] = PACKET3(PACKET3_WRITE_DATA, 3);
	p[1] = WRITE_DATA_DST_MEM | WR_CONFIRM;
	p[2] = (uint32_t)GQ_DATA_GART;
	p[3] = (uint32_t)(GQ_DATA_GART >> 32);
	p[4] = GQ_DATA_SEQ;
	t0 = ticks;
	if ((err = rdna2_hq_submit(sc, &gq, p, nitems(p), &seq)) == 0)
		err = rdna2_hq_wait(sc, &gq, seq, 1000);
	ms = (ticks - t0) * 1000 / hz;
	(void)rdna2_ih_drain(sc, "gq");
	device_printf(sc->dev, "gq: ME pipe 0 queue 0 (%s): WRITE_DATA %s "
	    "(%#x), fence %s in %d ms, rptr report %u\n",
	    sc->db_on ? "doorbell" : "wptr register",
	    data[0] == GQ_DATA_SEQ ? "landed" : "MISSING", data[0],
	    err == 0 ? "landed" : "MISSING", ms, rdna2_hq_rptr(&gq));
	if (err != 0 || data[0] != GQ_DATA_SEQ) {
		rdna2_hq_report(sc, &gq, "check failed");
		err = EIO;
	}
	rdna2_hq_stop(sc, &gq);
	rdna2_hq_free(&gq);
	return (err);
}

/* Before the hubs go. */
void
rdna2_gq_stop(struct rdna2_softc *sc)
{
	rdna2_hq_stop(sc, &gq);
}

/* After bus mastering is off. */
void
rdna2_gq_free(struct rdna2_softc *sc)
{
	(void)sc;
	if (gq_data != NULL)
		contigfree(gq_data, PAGE_SIZE, M_DEVBUF);
	gq_data = NULL;
}
