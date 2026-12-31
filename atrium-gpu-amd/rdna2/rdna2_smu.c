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
#include "rdna2_gc.h"

#define PPSMC_MSG_GfxDeviceDriverReset	10
#define PPSMC_MSG_SetDriverDramAddrHigh	11
#define PPSMC_MSG_SetDriverDramAddrLow	12
#define PPSMC_MSG_TransferTableSmu2Dram	13
#define TABLE_SMU_METRICS		7
/* Carve-out bytes for the SMU's driver table (PSP 64-66 MiB, GART 80-81). */
#define SMU_TABLE_OFF			(96u << 20)
#define SMU_TABLE_SIZE			PAGE_SIZE
#define PPSMC_MODE2_RESET		2
#define MODE2_SETTLE_MS			150	/* after a mode-2 reset's answer */
#define PPSMC_RESULT_OK			1
#define SMU_WAIT_MS			3000
#define SMU_SPIN_US			1000	/* before the first pause */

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

/*
 * Poll the response register until non-zero, for at most SMU_WAIT_MS. spin: each
 * 10 us for the first ms, for DisallowGfxOff: work waits for that answer, which
 * took at most 0.94 ms in 3600 wakes, and 10 ms when looked for between pauses.
 */
static int
smu_wait(struct rdna2_softc *sc, uint64_t resp, uint32_t *v, bool spin)
{
	int i, us;

	for (i = 0; i < SMU_WAIT_MS; i++) {
		if (!rdna2_read_any(sc, resp, v))
			return (ENXIO);
		if (*v != 0)
			return (0);
		for (us = 0; spin && i == 0 && us < SMU_SPIN_US; us += 10) {
			DELAY(10);
			if (!rdna2_read_any(sc, resp, v))
				return (ENXIO);
			if (*v != 0)
				return (0);
		}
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
	err = smu_wait(sc, rresp, resp, false);
	if (err != 0) {
		device_printf(sc->dev, "smu: busy before message %u (%d)\n",
		    msg, err);
		return (err);
	}
	if (!rdna2_write_any(sc, rresp, 0) ||
	    !rdna2_write_any(sc, rarg, arg) ||
	    !rdna2_write_any(sc, rmsg, msg))
		return (ENXIO);
	err = smu_wait(sc, rresp, resp, msg == PPSMC_MSG_DisallowGfxOff);
	if (err != 0)
		device_printf(sc->dev, "smu: no answer to message %u (%d)\n",
		    msg, err);
	return (err);
}

/* A message whose answer carries a value (in the argument register). */
int
rdna2_smu_msg_out(struct rdna2_softc *sc, uint32_t msg, uint32_t arg,
    uint32_t *resp, uint32_t *out)
{
	uint64_t rmsg, rarg, rresp;
	int err;

	*out = 0;
	if ((err = rdna2_smu_msg(sc, msg, arg, resp)) != 0)
		return (err);
	if (!smu_regs(sc, &rmsg, &rarg, &rresp) ||
	    !rdna2_read_any(sc, rarg, out))
		return (ENXIO);
	return (0);
}

/* RLC enabled: GFX was brought up (by us or an earlier driver). */
bool
rdna2_rlc_running(struct rdna2_softc *sc)
{
	return (sc->ip.gc.nbase >= 2 && gc1_r(sc, GC103_RLC_CNTL) != 0);
}

/*
 * GFX mode-2 reset through the SMU: GC, its microcode and RLC go back to
 * reset; the PSP, SMU and memory controller keep running. The PSP ring and
 * TMR must already be gone (rdna2_psp_stop).
 */
int
rdna2_gfx_reset(struct rdna2_softc *sc, const char *why)
{
	uint32_t resp, cntl = 0, boot = 0;
	int err;

	sx_xlock(&sc->smu_sx);
	err = rdna2_smu_msg(sc, PPSMC_MSG_GfxDeviceDriverReset,
	    PPSMC_MODE2_RESET, &resp);
	sx_xunlock(&sc->smu_sx);
	if (err == 0 && resp != PPSMC_RESULT_OK)
		err = EIO;
	/*
	 * The SMU can answer before the reset is over: no GC register and no
	 * SMU message until then. Also after an error, when a reset may still
	 * be on its way.
	 */
	pause("rdna2m2", MAX(1, MODE2_SETTLE_MS * hz / 1000));
	if (sc->ip.gc.nbase >= 2) {
		cntl = gc1_r(sc, GC103_RLC_CNTL);
		boot = gc1_r(sc, GC103_RLC_BOOTLOAD_STATUS);
	}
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

/*
 * One sample of the SMU's metrics table (smu13_driver_if_v13_0_5.h
 * SmuMetrics_t, driver interface 5: 18 little-endian u16s), sent by the
 * SMU into the carve-out at SMU_TABLE_OFF and read through BAR0. Only
 * reads: nothing here changes a clock or a power state.
 */
int
rdna2_smu_metrics(struct rdna2_softc *sc, const char *label)
{
	uint64_t mc = sc->fb_mc + SMU_TABLE_OFF;
	uint16_t m[18];
	uint32_t resp, grbm, cpc;
	u_int i;
	int err;
	bool gfxoff;

	if (sc->vram == NULL || sc->fb_mc == 0 ||
	    rman_get_size(sc->vram) < SMU_TABLE_OFF + SMU_TABLE_SIZE)
		return (ENXIO);
	sx_xlock(&sc->smu_sx);
	bus_set_region_4(sc->vram, SMU_TABLE_OFF, 0, SMU_TABLE_SIZE / 4);
	if ((err = rdna2_smu_msg(sc, PPSMC_MSG_SetDriverDramAddrHigh,
	    (uint32_t)(mc >> 32), &resp)) != 0 || resp != PPSMC_RESULT_OK ||
	    (err = rdna2_smu_msg(sc, PPSMC_MSG_SetDriverDramAddrLow,
	    (uint32_t)mc, &resp)) != 0 || resp != PPSMC_RESULT_OK ||
	    (err = rdna2_smu_msg(sc, PPSMC_MSG_TransferTableSmu2Dram,
	    TABLE_SMU_METRICS, &resp)) != 0 || resp != PPSMC_RESULT_OK) {
		sx_xunlock(&sc->smu_sx);
		device_printf(sc->dev, "smu: metrics (%s): refused (%d, "
		    "response %#x)\n", label, err, resp);
		return (err != 0 ? err : EIO);
	}
	for (i = 0; i < nitems(m); i++)
		m[i] = le16toh(bus_read_2(sc->vram, SMU_TABLE_OFF + 2 * i));
	sx_xunlock(&sc->smu_sx);
	/*
	 * GC registers only while GFX is held on: with GFXOFF allowed a GC
	 * read may find GFX powered down (0xdeadbeef printed instead). The
	 * sample itself does not wake GFX, so it can see GFXOFF.
	 */
	gfxoff = sc->gfxoff_on;
	if (gfxoff)
		sx_slock(&sc->gfx_sx);	/* no allow between check and read */
	if (sc->gfx_loaded && !rdna2_gfx_is_held(sc)) {
		grbm = cpc = 0xdeadbeef;
	} else {
		grbm = sc->gfx_loaded ? gc_r(sc, GRBM_STATUS) : 0;
		cpc = sc->gfx_loaded ? gc_r(sc, CP_CPC_BUSY_STAT) : 0;
	}
	if (gfxoff)
		sx_sunlock(&sc->gfx_sx);
	device_printf(sc->dev, "smu: metrics (%s): gfx %u MHz busy %u.%02u%%, "
	    "soc %u MHz, mem %u MHz; VDD %u mV %u mA %u mW, SOC %u mV %u mA "
	    "%u mW; gfx %u.%02u C, soc %u.%02u C; socket %u mW; throttle "
	    "%#x; GRBM_STATUS %#x CPC_BUSY %#x; SMUIO_GFX_MISC %#x\n", label, m[0], m[6] / 100, m[6] % 100,
	    m[1], m[4], m[8], m[10], m[12], m[9], m[11], m[13], m[14] / 100,
	    m[14] % 100, m[15] / 100, m[15] % 100, m[17], m[16], grbm, cpc,
	    rdna2_smuio_gfx_misc(sc));
	return (0);
}
