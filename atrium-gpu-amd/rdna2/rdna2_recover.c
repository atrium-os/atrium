/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_recover.c — a GFX reset under open clients (docs/spec/
 * atrium-gpu-amd-rdna2.md §5, "Recovery while clients are open").
 *
 * Some failures leave GC in a state only a reset clears: a TLB flush that
 * never acked (hub_wedged), a copy engine that would not freeze
 * (sdma_wedged), an HQD that would not stop (hq_bad). Before, they made
 * the device refuse client work until the mode-2 reset at detach, which
 * needs every client gone. Here the reset happens under the clients,
 * the way amdgpu's mode-2 recovery does (sienna_cichlid_mode2_*): the
 * engines are stopped, our PSP ring and TMR go, the SMU resets GFX, the
 * PSP loads every GFX/SDMA image again and autoloads the RLC, GFXHUB's GART
 * and every live VMID's context are programmed again, and the MEC and
 * SDMA start with each live queue's HQD or ring empty.
 *
 * What clients keep: their VMs (the page tables are in the carve-out,
 * which the reset leaves alone), BOs and queues. What they lose: every
 * submission that had not landed, which fails with EIO (each queue's dead
 * range). The queues take new work at once.
 *
 * Every client entry point that touches the GPU holds reset_sx shared
 * (rdna2_fe.c); the reset holds it exclusive, so no ioctl is half way
 * through a register sequence while GC goes down. It runs on the client
 * node's service task, after a service pass, and the pass runs again
 * after it, so dropped work fails at once.
 *
 * A reset that fails, or a fourth in a minute, leaves the device dead:
 * client work is refused with EIO and GC is not touched again until
 * detach.
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#define RECOVER_WINDOW_S	60	/* three resets in this window: dead */

/* Is a reset owed? *why names the cause. */
bool
rdna2_recover_needed(struct rdna2_softc *sc, const char **why)
{
	if (sc->gpu_dead || !sc->fe_on)
		return (false);
	if (atomic_readandclear_int(&sc->recover_req) != 0) {
		*why = "asked for (sysctl recover)";
		return (true);
	}
	if (sc->hub_wedged) {
		*why = "a TLB flush timed out";
		return (true);
	}
	if (sc->sdma_wedged) {
		*why = "the copy engine would not reset";
		return (true);
	}
	if (sc->hq_bad != 0) {
		*why = "a compute queue's HQD would not stop";
		return (true);
	}
	if (sc->gq_bad) {
		*why = "the graphics queue would not stop or reset";
		return (true);
	}
	return (false);
}

/* Give up: nothing touches GC again; client work fails with EIO. */
static void
recover_dead(struct rdna2_softc *sc)
{
	u_int i;

	sc->gpu_dead = true;
	mtx_lock(&sc->inv_mtx);
	sc->hub_wedged = true;		/* every flush fails at once */
	mtx_unlock(&sc->inv_mtx);
	mtx_lock(&sc->sdma_mtx);
	sc->sdma_wedged = true;		/* no copy work, no engine writes */
	mtx_unlock(&sc->sdma_mtx);
	mtx_lock(&sc->hq_mtx);
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if (sc->hq_live[i] != NULL)
			sc->hq_live[i]->live = false;	/* stops skip the HQD */
		sc->hq_live[i] = NULL;
	}
	sc->mec_on = false;
	sc->db_on = false;
	mtx_unlock(&sc->hq_mtx);
}

/*
 * Reset GFX under the open clients and bring every engine back. From the
 * service task only. 0: done, the clients' queues run on. EIO: the device
 * is dead (recover_dead).
 */
int
rdna2_recover(struct rdna2_softc *sc, const char *why)
{
	struct timeval t0, t1;
	bool sdma_was;
	u_int i, recent = 0, queues = 0;
	int err, err2, ms;

	for (i = 0; i < nitems(sc->reset_ticks); i++)
		if (sc->reset_ticks[i] != 0 &&
		    ticks - sc->reset_ticks[i] < RECOVER_WINDOW_S * hz)
			recent++;
	if (recent == nitems(sc->reset_ticks)) {
		device_printf(sc->dev, "recover: %s, but %u resets in the last "
		    "%d s: giving up; client work fails until detach\n", why,
		    recent, RECOVER_WINDOW_S);
		recover_dead(sc);
		return (EIO);
	}
	getmicrouptime(&t0);
	sx_xlock(&sc->reset_sx);
	rdna2_gfx_get(sc);		/* GFX up: no GFXOFF under the reset */
	sc->recovering = true;
	for (i = 0; i < nitems(sc->hq_live); i++)
		if (sc->hq_live[i] != NULL)
			queues++;
	device_printf(sc->dev, "recover: %s; resetting GFX under %u open "
	    "compute queue(s)\n", why, queues);

	/* Stop: copy engine, MEC; what already landed is counted. */
	sdma_was = rdna2_sdma_quiesce(sc);
	mtx_lock(&sc->hq_mtx);
	rdna2_mec_disable(sc);
	mtx_unlock(&sc->hq_mtx);
	(void)rdna2_ih_drain(sc, NULL);

	/* Reset and reload, as at attach (BAR0 stays mapped). */
	rdna2_psp_unload(sc);
	err = rdna2_gfx_reset(sc, "recovery");
	if (err == 0)
		err = rdna2_psp_reload(sc);
	if (err == 0) {
		pause("rdna2rl", hz / 10);	/* RLC autoload, as at attach */
		if (!rdna2_rlc_running(sc))
			err = EIO;
	}
	/* Memory first: GFXHUB's GART, then every client VMID. */
	if (err == 0)
		err = rdna2_gfxhub_restore(sc);
	if (err == 0) {
		sx_xlock(&sc->vm_sx);
		err = rdna2_vm_restore(sc);
		sx_xunlock(&sc->vm_sx);
	}
	/* Engines: a queue that will not take fails alone. */
	err2 = 0;
	if (err == 0) {
		err2 = rdna2_hq_restore(sc);
		rdna2_sdma_restore(sc, sdma_was);
	}
	if (err == 0 && sc->gfxoff_on)
		rdna2_gfxoff_rlc(sc, true);	/* the reset cleared it */
	if (err != 0)
		recover_dead(sc);
	sc->gpu_resets++;
	for (i = nitems(sc->reset_ticks) - 1; i > 0; i--)
		sc->reset_ticks[i] = sc->reset_ticks[i - 1];
	sc->reset_ticks[0] = ticks != 0 ? ticks : 1;
	sc->recovering = false;
	if (err == 0)
		rdna2_gfx_put(sc);	/* dead: GFX stays held on */
	sx_xunlock(&sc->reset_sx);
	getmicrouptime(&t1);
	ms = (int)((t1.tv_sec - t0.tv_sec) * 1000 +
	    (t1.tv_usec - t0.tv_usec) / 1000);
	device_printf(sc->dev, "recover: %s in %d ms (reset %u)%s; %s\n",
	    err == 0 ? "done" : "FAILED", ms, sc->gpu_resets,
	    err2 != 0 ? ", a queue would not take" : "",
	    err == 0 ? "unlanded work fails with EIO, queues run on" :
	    "client work fails until detach");
	return (err);
}
