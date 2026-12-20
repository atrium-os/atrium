/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_smu.c — the platform SMU (MP1 13.0.5) from the RDNA2 iGPU's side:
 * its message mailbox, and the GFX mode-2 reset that returns GC to the state
 * the platform left it in (docs/spec/atrium-gpu-amd-rdna2.md stage 1).
 *
 * The mailbox is past BAR5 and is reached through NBIO's indirect pair. The
 * protocol is the MIT-licensed smu_cmn.c one: wait for the previous answer,
 * clear the response, write the argument, write the message, wait for a
 * non-zero response (1 = OK). Message and argument numbers are
 * smu_v13_0_5_ppsmc.h's.
 */
#include "rdna2.h"

#define PPSMC_MSG_GfxDeviceDriverReset	10
#define PPSMC_MODE2_RESET		2
#define PPSMC_RESULT_OK			1
#define SMU_WAIT_MS			3000

static bool
smu_regs(struct rdna2_softc *sc, uint64_t *msg, uint64_t *arg, uint64_t *resp)
{
	const struct rdna2_ip_ver *mp1 = &sc->ip.mp1;

	if (mp1->major != 13 || mp1->minor != 0 || mp1->rev != 5 ||
	    !sc->indirect_ok)
		return (false);
	return (rdna2_reg(mp1, 0, MP1_1305_C2PMSG_2, msg) &&
	    rdna2_reg(mp1, 0, MP1_1305_C2PMSG_34, arg) &&
	    rdna2_reg(mp1, 0, MP1_1305_C2PMSG_33, resp));
}

/* Poll the response register until non-zero, for at most SMU_WAIT_MS. */
static int
smu_wait(struct rdna2_softc *sc, uint64_t resp, uint32_t *v)
{
	int i;

	for (i = 0; i < SMU_WAIT_MS; i++) {
		if (!rdna2_read_any(sc, resp, v))
			return (ENXIO);
		if (*v != 0)
			return (0);
		pause("rdna2sm", MAX(1, hz / 1000));
	}
	return (ETIMEDOUT);
}

int
rdna2_smu_msg(struct rdna2_softc *sc, uint32_t msg, uint32_t arg,
    uint32_t *resp)
{
	uint64_t rmsg, rarg, rresp;
	int err;

	*resp = 0;
	if (!smu_regs(sc, &rmsg, &rarg, &rresp)) {
		device_printf(sc->dev, "smu: %u.%u.%u mailbox not known\n",
		    sc->ip.mp1.major, sc->ip.mp1.minor, sc->ip.mp1.rev);
		return (ENODEV);
	}
	/* The SMU must have answered whatever was sent before. */
	err = smu_wait(sc, rresp, resp);
	if (err != 0) {
		device_printf(sc->dev, "smu: busy before message %u (%d)\n",
		    msg, err);
		return (err);
	}
	if (!rdna2_write_any(sc, rresp, 0) ||
	    !rdna2_write_any(sc, rarg, arg) ||
	    !rdna2_write_any(sc, rmsg, msg))
		return (ENXIO);
	err = smu_wait(sc, rresp, resp);
	if (err != 0)
		device_printf(sc->dev, "smu: no answer to message %u (%d)\n",
		    msg, err);
	return (err);
}

/* RLC enabled: GFX was brought up (by us or an earlier driver). */
bool
rdna2_rlc_running(struct rdna2_softc *sc)
{
	uint64_t byte;
	uint32_t v;

	return (rdna2_reg(&sc->ip.gc, 1, GC103_RLC_CNTL, &byte) &&
	    rdna2_read_any(sc, byte, &v) && v != 0);
}

/*
 * GFX mode-2 reset through the SMU: GC, its microcode and RLC go back to
 * reset; the PSP, SMU and memory controller keep running. The PSP ring and
 * TMR must already be gone (rdna2_psp_stop).
 */
int
rdna2_gfx_reset(struct rdna2_softc *sc, const char *why)
{
	uint64_t cntl_b, boot_b;
	uint32_t resp, cntl = 0, boot = 0;
	int err;

	err = rdna2_smu_msg(sc, PPSMC_MSG_GfxDeviceDriverReset,
	    PPSMC_MODE2_RESET, &resp);
	if (err == 0 && resp != PPSMC_RESULT_OK)
		err = EIO;
	if (rdna2_reg(&sc->ip.gc, 1, GC103_RLC_CNTL, &cntl_b))
		(void)rdna2_read_any(sc, cntl_b, &cntl);
	if (rdna2_reg(&sc->ip.gc, 1, GC103_RLC_BOOTLOAD_STATUS, &boot_b))
		(void)rdna2_read_any(sc, boot_b, &boot);
	device_printf(sc->dev, "smu: mode-2 reset (%s): %s, response %#x; "
	    "RLC_CNTL %#x, RLC bootload %#x\n", why, err == 0 ? "done" :
	    "failed", resp, cntl, boot);
	if (err == 0) {
		sc->gfx_loaded = false;
		if (cntl != 0)
			err = EBUSY;	/* the reset did not reach GC */
	}
	return (err);
}
