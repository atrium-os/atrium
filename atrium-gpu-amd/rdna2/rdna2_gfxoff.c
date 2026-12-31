/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_gfxoff.c — GFXOFF on the RDNA2 iGPU (GC 10.3.6, SMU 13.0.5): the
 * SMU powers GFX down while it is idle and nothing holds it on
 * (docs/spec/atrium-gpu-amd-rdna2.md §5, "GFXOFF").
 *
 * The RLC side is gfx_v10_0's for GC 10.3.6 (MIT): GFX clock gating and
 * the CP's GUI idle signals (without them the RLC never powered GFX
 * down), the save-restore machine on (gfx_v10_0_rlc_enable_srm),
 * RLC_PG_CNTL.GFX_POWER_GATING_ENABLE
 * with the RLC-SMU handshake left on (bit 23 clear), and a CGPG hysteresis
 * of 0x4E20 refclks in RLC_PG_DELAY_3 (gfx_v10_cntl_power_gating), in RLC
 * safe mode. The SMU side is smu_v13_0_gfx_off_control: AllowGfxOff and
 * DisallowGfxOff.
 *
 * A GC register read or write while GFX is powered down can hang the
 * APU, so the driver touches GC only while it holds GFX on, as
 * amdgpu_gfx_off_ctrl does: the first hold sends DisallowGfxOff (the SMU
 * powers GFX up and keeps it up), and 100 ms after the last hold goes
 * AllowGfxOff is sent again. Every client entry point holds it
 * (rdna2_fe.c FE_GATE), as do the service task's fault handling, a GPU
 * reset and detach. Work already queued needs no hold: the SMU leaves
 * GFX up while the CP is busy, and a doorbell wakes it.
 *
 * The SMU's answer does not prove that the CP runs, so after each wake the
 * KIQ is asked for a fence before GC is touched (gfx_ping). The host froze
 * twice while a compute queue was programmed by registers just after a wake
 * (2026-12-30; the cause is not proven). With the ping and queues mapped by
 * the KIQ (rdna2_hq.c) 750 wakes passed.
 *
 * RLC power gating needs no SMU message and outlives a guest, so with
 * GFXOFF off it is cleared and read back (rdna2_pg_off).
 *
 * Off unless kenv hw.atrium_rdna2.gfxoff=1, and only with doorbells (the
 * write-pointer polling fallback writes GC registers from the tick).
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#define PPSMC_MSG_GetEnabledSmuFeatures	16
#define PPSMC_MSG_AllowGfxOff		22
#define PPSMC_MSG_DisallowGfxOff	23
#define PPSMC_RESULT_OK			1
#define FEATURE_GFXOFF_BIT		49	/* smu_v13_0_5_pmfw.h */
/* gc_10_3_0_offset.h / _sh_mask.h, segment 1. */
#define RLC_PG_CNTL			0x4c43
#define RLC_PG_CNTL_GFX_PG_ENABLE	0x00000001u
#define RLC_PG_CNTL_SMU_HANDSHAKE_OFF	0x00800000u
#define RLC_PG_DELAY_3			0x4c78
#define RLC_PG_DELAY_3_CGPG_HYST	0x4E20u	/* 16 bits on Vangogh RLC fw */
#define RLC_SRM_CNTL			0x4c80
#define RLC_SRM_CNTL_ENABLE		0x00000001u
#define RLC_SRM_CNTL_AUTO_INCR		0x00000002u
#define GFX_ALLOW_DELAY_MS		100	/* amdgpu's GFX_OFF_DELAY_ENABLE */
/* SMUIO, segment 0: not a GC register, so readable while GFX is off. */
#define SMUIO_GFX_MISC_CNTL		0x00c5

/*
 * SMUIO_GFX_MISC_CNTL raw (yellow carp keeps PWR_GFXOFF_STATUS in bits
 * 2:1). This chip's SMUIO is 13.0.10, where it reads a constant 0x17
 * with GFXOFF on or off: printed in the power sample, not relied on.
 */
uint32_t
rdna2_smuio_gfx_misc(struct rdna2_softc *sc)
{
	uint64_t byte;
	uint32_t v;

	if (!sc->ip.smuio.present ||
	    !rdna2_reg(&sc->ip.smuio, 0, SMUIO_GFX_MISC_CNTL, &byte) ||
	    !rdna2_read_any(sc, byte, &v))
		return (0xffffffff);
	return (v);
}

/* EIO: the SMU answered, but not OK. Any other error: no answer. */
static int
gfx_msg(struct rdna2_softc *sc, uint32_t msg, uint32_t *resp)
{
	int err;

	sx_xlock(&sc->smu_sx);
	err = rdna2_smu_msg(sc, msg, 0, resp);
	sx_xunlock(&sc->smu_sx);
	if (err == 0 && *resp != PPSMC_RESULT_OK)
		err = EIO;
	if (err != 0)
		device_printf(sc->dev, "gfxoff: SMU message %u: %s (%d, "
		    "response %#x)\n", msg, err == EIO ? "answered, not OK" :
		    "no answer", err, *resp);
	return (err);
}

/* As recover_dead: no DMA, then the flag. Any context. */
static void
gfx_give_up(struct rdna2_softc *sc)
{
	if (sc->gpu_dead)
		return;
	pci_disable_busmaster(sc->dev);
	atomic_thread_fence_rel();
	sc->gpu_dead = true;
	device_printf(sc->dev, "gfxoff: the device is given up: client work "
	    "fails until detach\n");
}

/*
 * GFX up and kept up, whatever an earlier driver or guest left: the SMU is the
 * SoC's and outlives both. An MP1 message, no GC access. Until it is answered
 * GC registers are refused. Attach calls it before its first GC access, and
 * detach before and after its last.
 */
int
rdna2_gfxoff_forbid(struct rdna2_softc *sc, const char *when)
{
	uint32_t resp;
	int err;

	if (sc->gfx_lost) {
		device_printf(sc->dev, "gfxoff: %s: GFX was lost at a wake; GC "
		    "registers stay refused\n", when);
		return (EIO);
	}
	err = gfx_msg(sc, PPSMC_MSG_DisallowGfxOff, &resp);
	if (!sc->gfxoff_on)		/* not at every hold */
		device_printf(sc->dev, "gfxoff: %s: DisallowGfxOff: response "
		    "%#x (%d)\n", when, resp, err);
	if (err == 0)
		sc->gfx_off = false;
	else
		device_printf(sc->dev, "gfxoff: %s: DisallowGfxOff failed (%d); "
		    "GC registers %s\n", when, err, sc->gfx_off ?
		    "stay refused" : "were up before it");
	return (err);
}

/*
 * A GC register access with GFX possibly down: a missing hold, so a bug to
 * find. Its caller would act on all ones, so the device is given up. This does
 * not make a missing hold safe: one that looked just before GFXOFF was allowed
 * still reaches the bus. Any context: the first few are said, all counted.
 */
void
rdna2_gfx_refused_say(struct rdna2_softc *sc, bus_size_t off, bool wr)
{
	if (atomic_fetchadd_int(&sc->gfx_refused, 1) < 8)
		device_printf(sc->dev, "gfxoff: a GC register %s at %#jx was "
		    "REFUSED: GFX may be powered down\n", wr ? "write" : "read",
		    (uintmax_t)off);
	gfx_give_up(sc);
}

/* GFX clock gating (gfx_v10_0_update_gfx_clock_gating), GC 10.3.6. */
#define RLC_CGTT_MGCG_OVERRIDE		0x4c48	/* segment 1 */
#define MGCG_OV_RLC_CGTT_SCLK		0x00000002u
#define MGCG_OV_GFXIP_MGCG		0x00000004u
#define MGCG_OV_GFXIP_CGCG		0x00000008u
#define MGCG_OV_GFXIP_CGLS		0x00000010u
#define MGCG_OV_GRBM_CGTT_SCLK		0x00000020u
#define MGCG_OV_GFXIP_MGLS		0x00000040u
#define MGCG_OV_GFXIP_GFX3D_CG		0x00000080u
#define MGCG_OV_GFXIP_FGCG		0x00000100u
#define MGCG_OV_ENABLE_CGTS_LEGACY	0x00010000u
#define RLC_CLK_CNTL			0x5b31	/* segment 1 */
#define RLC_CLK_SRAM_CLK_GATER_OV	0x00000100u
#define CGTT_VGT_CLK_CTRL		0x5084	/* segment 1 */
#define CGTT_IA_CLK_CTRL		0x5085
#define CGTT_WD_CLK_CTRL		0x5086
#define RLC_MEM_SLP_CNTL		0x4c06	/* segment 1 */
#define CP_MEM_SLP_CNTL			0x1e19	/* segment 0 */
#define MEM_LS_EN			0x00000001u
#define RLC_CGCG_CGLS_CTRL		0x4c49	/* segment 1 */
#define RLC_CGCG_CGLS_CTRL_3D		0x4cc5	/* segment 1 */
#define CGCG_CGLS_ON			(0x36u << 8 | 0x0fu << 2 | 0x3u)
#define CGCG_CGLS_EN			0x3u
#define CP_INT_CNTL_RING0		0x1e0a	/* segment 0; RING1 next */
/* CMP_BUSY, CNTX_BUSY, CNTX_EMPTY, GFX_IDLE: what the RLC idles GFX on. */
#define CP_INT_GUI_IDLE			0x003c0000u
#define CP_RB_WPTR_POLL_CNTL		0x0f62	/* segment 0 */
#define WPTR_POLL_IDLE			(0x0090u << 16 | 0x0100u)

static void
gfx_cg(struct rdna2_softc *sc, bool on)
{
	const uint32_t mg = MGCG_OV_GRBM_CGTT_SCLK | MGCG_OV_RLC_CGTT_SCLK |
	    MGCG_OV_GFXIP_MGCG | MGCG_OV_GFXIP_MGLS | MGCG_OV_GFXIP_FGCG |
	    MGCG_OV_ENABLE_CGTS_LEGACY;
	uint32_t ov;

	if (on) {
		/* Fine grain, then medium grain, then 3D and coarse grain. */
		gc1_w(sc, RLC_CLK_CNTL, gc1_r(sc, RLC_CLK_CNTL) &
		    ~RLC_CLK_SRAM_CLK_GATER_OV);
		gc1_w(sc, GRBM_GFX_INDEX, GRBM_GFX_INDEX_BCAST);
		gc1_w(sc, CGTT_WD_CLK_CTRL, 0xff000000);
		gc1_w(sc, CGTT_VGT_CLK_CTRL, 0xff000000);
		gc1_w(sc, CGTT_IA_CLK_CTRL, 0xff000000);
		ov = gc1_r(sc, RLC_CGTT_MGCG_OVERRIDE) & ~mg;
		gc1_w(sc, RLC_CGTT_MGCG_OVERRIDE, ov);
		gc1_w(sc, RLC_MEM_SLP_CNTL, gc1_r(sc, RLC_MEM_SLP_CNTL) |
		    MEM_LS_EN);
		gc_w(sc, CP_MEM_SLP_CNTL, gc_r(sc, CP_MEM_SLP_CNTL) | MEM_LS_EN);
		ov &= ~(MGCG_OV_GFXIP_GFX3D_CG | MGCG_OV_GFXIP_CGCG |
		    MGCG_OV_GFXIP_CGLS);
		gc1_w(sc, RLC_CGTT_MGCG_OVERRIDE, ov);
		gc1_w(sc, RLC_CGCG_CGLS_CTRL_3D, CGCG_CGLS_ON);
		gc1_w(sc, RLC_CGCG_CGLS_CTRL, CGCG_CGLS_ON);
		gc_w(sc, CP_RB_WPTR_POLL_CNTL, WPTR_POLL_IDLE);
		/* gfx_v10_0_enable_gui_idle_interrupt, ME pipes 0 and 1. */
		gc_w(sc, CP_INT_CNTL_RING0, gc_r(sc, CP_INT_CNTL_RING0) |
		    CP_INT_GUI_IDLE);
		gc_w(sc, CP_INT_CNTL_RING0 + 1,
		    gc_r(sc, CP_INT_CNTL_RING0 + 1) | CP_INT_GUI_IDLE);
	} else {
		gc_w(sc, CP_INT_CNTL_RING0, gc_r(sc, CP_INT_CNTL_RING0) &
		    ~CP_INT_GUI_IDLE);
		gc_w(sc, CP_INT_CNTL_RING0 + 1,
		    gc_r(sc, CP_INT_CNTL_RING0 + 1) & ~CP_INT_GUI_IDLE);
		/* Coarse grain and 3D first, then medium and fine grain. */
		gc1_w(sc, RLC_CGCG_CGLS_CTRL, gc1_r(sc, RLC_CGCG_CGLS_CTRL) &
		    ~CGCG_CGLS_EN);
		gc1_w(sc, RLC_CGCG_CGLS_CTRL_3D,
		    gc1_r(sc, RLC_CGCG_CGLS_CTRL_3D) & ~CGCG_CGLS_EN);
		gc1_w(sc, RLC_CGTT_MGCG_OVERRIDE,
		    gc1_r(sc, RLC_CGTT_MGCG_OVERRIDE) | mg);
		gc_w(sc, CP_MEM_SLP_CNTL, gc_r(sc, CP_MEM_SLP_CNTL) & ~MEM_LS_EN);
		gc1_w(sc, RLC_MEM_SLP_CNTL, gc1_r(sc, RLC_MEM_SLP_CNTL) &
		    ~MEM_LS_EN);
		gc1_w(sc, RLC_CLK_CNTL, gc1_r(sc, RLC_CLK_CNTL) |
		    RLC_CLK_SRAM_CLK_GATER_OV);
	}
}

/*
 * The RLC's clock and power gating, on or off (gfx_v10_0's clock gating,
 * then gfx_v10_cntl_pg for 10.3.6), with the save-restore machine on.
 * The RLC asks the SMU for GFXOFF only once coarse grain clock gating
 * has gated GFX idle. GFX must be held on.
 */
void
rdna2_gating_locked(struct rdna2_softc *sc, bool on)
{
	uint32_t pg;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	(void)rdna2_rlc_safe_mode(sc, true);
	if (sc->gfxoff_cg && on)
		gfx_cg(sc, true);
	if (on)
		gc1_w(sc, RLC_SRM_CNTL, gc1_r(sc, RLC_SRM_CNTL) |
		    RLC_SRM_CNTL_ENABLE | RLC_SRM_CNTL_AUTO_INCR);
	pg = gc1_r(sc, RLC_PG_CNTL) & ~RLC_PG_CNTL_SMU_HANDSHAKE_OFF;
	pg = on && (sc->gfxoff_test & (RDNA2_GT_NO_PG | RDNA2_GT_PG_HOLD)) ==
	    0 ?
	    pg | RLC_PG_CNTL_GFX_PG_ENABLE :
	    pg & ~RLC_PG_CNTL_GFX_PG_ENABLE;
	gc1_w(sc, RLC_PG_CNTL, pg);
	if (on)
		gc1_w(sc, RLC_PG_DELAY_3, sc->ga_hyst != 0 ?
		    (uint32_t)sc->ga_hyst & 0xffff : RLC_PG_DELAY_3_CGPG_HYST);
	if (sc->gfxoff_cg && !on)
		gfx_cg(sc, false);
	(void)rdna2_rlc_safe_mode(sc, false);
}

void
rdna2_gfxoff_rlc(struct rdna2_softc *sc, bool on)
{
	mtx_lock(&sc->hq_mtx);
	rdna2_gating_locked(sc, on);
	for (u_int i = 0; on && i < nitems(sc->hq_live); i++)
		if (sc->hq_live[i] != NULL)
			sc->hq_live[i]->ready_t = sbinuptime();
	mtx_unlock(&sc->hq_mtx);
}

/* Trial: gating taken off piece by piece under a ring that is not read. hq_mtx. */
const char *
rdna2_gating_step(struct rdna2_softc *sc, u_int step)
{
	static const char *const name[RDNA2_GT_STEPS] = { "coarse clock gating "
	    "off", "CP and RLC memory sleep off", "all clock gating off",
	    "RLC power gating off" };

	(void)rdna2_rlc_safe_mode(sc, true);
	switch (step) {
	case 0:
		gc1_w(sc, RLC_CGCG_CGLS_CTRL, gc1_r(sc, RLC_CGCG_CGLS_CTRL) &
		    ~CGCG_CGLS_EN);
		gc1_w(sc, RLC_CGCG_CGLS_CTRL_3D,
		    gc1_r(sc, RLC_CGCG_CGLS_CTRL_3D) & ~CGCG_CGLS_EN);
		break;
	case 1:
		gc_w(sc, CP_MEM_SLP_CNTL, gc_r(sc, CP_MEM_SLP_CNTL) & ~MEM_LS_EN);
		gc1_w(sc, RLC_MEM_SLP_CNTL, gc1_r(sc, RLC_MEM_SLP_CNTL) &
		    ~MEM_LS_EN);
		break;
	case 2:
		gfx_cg(sc, false);
		break;
	case 3:
		gc1_w(sc, RLC_PG_CNTL, gc1_r(sc, RLC_PG_CNTL) &
		    ~RLC_PG_CNTL_GFX_PG_ENABLE);
		break;
	}
	(void)rdna2_rlc_safe_mode(sc, false);
	return (name[step]);
}

uint32_t
rdna2_pg_cntl(struct rdna2_softc *sc)
{
	return (gc1_r(sc, RLC_PG_CNTL));
}

/* RLC power gating's enable bit alone, read back. hq_mtx; GFX held on. */
static int
pg_enable(struct rdna2_softc *sc, bool on)
{
	uint32_t v;
	int err;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	err = rdna2_rlc_safe_mode(sc, true);
	v = gc1_r(sc, RLC_PG_CNTL) & ~RLC_PG_CNTL_GFX_PG_ENABLE;
	if (on)
		v |= RLC_PG_CNTL_GFX_PG_ENABLE;
	if (err == 0) {
		gc1_w(sc, RLC_PG_CNTL, v);
		if (((gc1_r(sc, RLC_PG_CNTL) ^ v) &
		    RLC_PG_CNTL_GFX_PG_ENABLE) != 0)
			err = EIO;
	}
	(void)rdna2_rlc_safe_mode(sc, false);
	return (err);
}

/*
 * No power gating while a graphics queue starts (gq_start). Where it is off
 * already nothing is touched and *paused is false. An error: it may still be
 * on, so the queue must not start.
 */
int
rdna2_pg_pause(struct rdna2_softc *sc, bool *paused)
{
	int err;

	*paused = false;
	if ((gc1_r(sc, RLC_PG_CNTL) & RLC_PG_CNTL_GFX_PG_ENABLE) == 0)
		return (0);
	if ((err = pg_enable(sc, false)) != 0) {
		device_printf(sc->dev, "power gating: not paused for a "
		    "graphics queue (%d)\n", err);
		return (err);
	}
	*paused = true;
	sc->pg_pauses++;
	return (0);
}

/* A failure costs power, not work: it stays off until a GPU reset. */
void
rdna2_pg_resume(struct rdna2_softc *sc)
{
	int err;

	if ((err = pg_enable(sc, true)) != 0)
		device_printf(sc->dev, "power gating: not on again after a "
		    "graphics queue started (%d)\n", err);
}

/*
 * RLC power gating off, whatever an earlier driver or the firmware left, and
 * read back. The RLC runs and GFX is held on. EIO: it does not read as off.
 * ETIMEDOUT: it does, but the RLC did not answer safe mode, so it is not well.
 */
int
rdna2_pg_off(struct rdna2_softc *sc, const char *when)
{
	uint32_t was, now;
	int safe;

	mtx_lock(&sc->hq_mtx);
	safe = rdna2_rlc_safe_mode(sc, true);
	was = gc1_r(sc, RLC_PG_CNTL);
	if (was != 0xffffffff)
		gc1_w(sc, RLC_PG_CNTL, was & ~RLC_PG_CNTL_GFX_PG_ENABLE);
	now = gc1_r(sc, RLC_PG_CNTL);
	(void)rdna2_rlc_safe_mode(sc, false);
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "power gating: %s: RLC_PG_CNTL %#x -> %#x, "
	    "RLC_CGCG_CGLS_CTRL %#x%s%s\n", when, was, now,
	    gc1_r(sc, RLC_CGCG_CGLS_CTRL),
	    safe != 0 ? "; RLC SAFE MODE DID NOT ANSWER" : "",
	    (now & RLC_PG_CNTL_GFX_PG_ENABLE) != 0 ? "; NOT OFF" : "");
	if ((now & RLC_PG_CNTL_GFX_PG_ENABLE) != 0)
		return (EIO);
	return (safe != 0 ? ETIMEDOUT : 0);
}

/*
 * RDNA2_GT_PG_HOLD: RLC power gating only while nobody holds GFX, so it can't
 * start in the gap before a job. Set just before the allow, cleared after a
 * wake's ping. gfx_sx held; GFX is up.
 */
static int
gfx_pg(struct rdna2_softc *sc, bool on)
{
	uint32_t v;
	int err;

	mtx_lock(&sc->hq_mtx);
	err = rdna2_rlc_safe_mode(sc, true);
	if (err == 0) {
		v = gc1_r(sc, RLC_PG_CNTL) & ~RLC_PG_CNTL_GFX_PG_ENABLE;
		if (on)
			v |= RLC_PG_CNTL_GFX_PG_ENABLE;
		gc1_w(sc, RLC_PG_CNTL, v);
		if (((gc1_r(sc, RLC_PG_CNTL) ^ v) &
		    RLC_PG_CNTL_GFX_PG_ENABLE) != 0)
			err = EIO;
	}
	(void)rdna2_rlc_safe_mode(sc, false);
	mtx_unlock(&sc->hq_mtx);
	if (err != 0)
		device_printf(sc->dev, "gfxoff: RLC power gating %s failed "
		    "(%d)\n", on ? "on" : "off", err);
	else if (on)
		sc->pg_ons++;
	else
		sc->pg_offs++;
	return (err);
}

/* If it can't be set no allow goes out, so it is cleared here, or GFX given up. */
static bool
gfx_pg_allow(struct rdna2_softc *sc)
{
	if (gfx_pg(sc, true) == 0)
		return (true);
	if (gfx_pg(sc, false) != 0) {
		sc->gfx_off = sc->gfx_lost = true;
		gfx_give_up(sc);
	}
	return (false);
}

/* 100 ms after the last hold went: let the SMU power GFX down. */
static void
gfx_allow(void *arg, int pending __unused)
{
	struct rdna2_softc *sc = arg;
	uint32_t resp;

	if ((sc->gfxoff_test & RDNA2_GT_NO_ALLOW) != 0)
		return;
	sx_xlock(&sc->gfx_sx);
	/*
	 * Not with a reset owed: the wake for it would ask a KIQ that may be what
	 * hangs. Asked again until the reset is done, for it may be put off, and
	 * then no put would come.
	 */
	if (sc->gfxoff_on && sc->gfx_holds == 0 && !sc->gfx_off &&
	    !sc->gpu_dead && rdna2_reset_owed(sc)) {
		if (sc->gfxoff_allow_skips++ % 60 == 0)
			device_printf(sc->dev, "gfxoff: not allowed, a GPU reset "
			    "is owed (skip %u)\n", sc->gfxoff_allow_skips);
		taskqueue_enqueue_timeout(sc->fe_tq, &sc->gfx_allow_task, hz);
	} else if (sc->gfxoff_on && sc->gfx_holds == 0 && !sc->gfx_off &&
	    !sc->gpu_dead && ((sc->gfxoff_test & RDNA2_GT_PG_HOLD) == 0 ||
	    gfx_pg_allow(sc))) {
		/* Before it is sent; a failed one may still have been taken. */
		sc->gfx_off = true;
		if (gfx_msg(sc, PPSMC_MSG_AllowGfxOff, &resp) == 0)
			sc->gfxoff_allows++;
	}
	sx_xunlock(&sc->gfx_sx);
}

#define GFX_PING_MS	100	/* the slowest of 750 took 1.0 ms */

/*
 * The SMU's OK can come before GFX is up. So the CP is asked, through memory and
 * a doorbell, with GC registers still refused. No answer: GFX is taken as lost,
 * and no GC register is touched again, detach included (rdna2_gfxoff_forbid).
 * A KIQ that goes silent later, under a hold, is a GPU hang with GFX up: that
 * is a GPU reset (hq_mark_bad). gfx_sx held.
 */
static void
gfx_ping(struct rdna2_softc *sc)
{
	u_int us = 0;
	int err;

	sc->gfx_off = true;
	err = rdna2_kiq_ping(sc, GFX_PING_MS, &us);
	if (err == 0) {
		sc->gfx_off = false;
		sc->pings++;
		sc->ping_max_us = MAX(sc->ping_max_us, us);
		return;
	}
	sc->gfx_lost = true;
	device_printf(sc->dev, "gfxoff: PING LOST: no answer from the KIQ after "
	    "a wake (%d, %u us)\n", err, us);
	gfx_give_up(sc);
}

/*
 * Hold GFX on: after this, GC registers are safe to touch. Sleeps. If the SMU
 * or the KIQ does not answer, GFX may be down for good: the device is dead, and GC
 * registers stay refused.
 */
void
rdna2_gfx_get(struct rdna2_softc *sc)
{
	if (!sc->gfxoff_on)
		return;
	sx_xlock(&sc->gfx_sx);
	if (sc->gfx_holds++ == 0 && sc->gfx_off) {
		/* The SMU answers once GFX is up (smu_v13_0_gfx_off_control). */
		if (rdna2_gfxoff_forbid(sc, "a hold") == 0) {
			sc->gfxoff_wakes++;
			gfx_ping(sc);
			if ((sc->gfxoff_test & RDNA2_GT_PG_HOLD) != 0 &&
			    !sc->gfx_off && gfx_pg(sc, false) != 0) {
				sc->gfx_off = sc->gfx_lost = true;
				gfx_give_up(sc);
			}
		} else
			gfx_give_up(sc);
	}
	sx_xunlock(&sc->gfx_sx);
}

void
rdna2_gfx_put(struct rdna2_softc *sc)
{
	if (!sc->gfxoff_on)
		return;
	sx_xlock(&sc->gfx_sx);
	if (sc->gfx_holds == 0) {
		device_printf(sc->dev, "gfxoff: a hold put back twice; ignored\n");
		sx_xunlock(&sc->gfx_sx);
		return;
	}
	if (--sc->gfx_holds == 0 && sc->fe_tq != NULL)
		taskqueue_enqueue_timeout(sc->fe_tq, &sc->gfx_allow_task,
		    MAX(1, GFX_ALLOW_DELAY_MS * hz / 1000));
	sx_xunlock(&sc->gfx_sx);
}

/* May GC registers be touched now? For reads that must not wake GFX. */
bool
rdna2_gfx_is_held(struct rdna2_softc *sc)
{
	return (!sc->gfx_off);
}

/*
 * Turn GFXOFF on, once the client node runs (its taskqueue carries the
 * allow task). Refused without doorbells, or if the SMU has no GFXOFF.
 */
int
rdna2_gfxoff_start(struct rdna2_softc *sc)
{
	uint32_t resp, lo = 0, hi = 0;
	int err;

	if (sc->gfxoff_on || sc->fe_tq == NULL)
		return (EINVAL);
	if (!sc->db_on && sc->doorbell == NULL) {
		device_printf(sc->dev, "gfxoff: needs doorbells; left off\n");
		return (ENXIO);
	}
	sx_xlock(&sc->smu_sx);
	err = rdna2_smu_msg_out(sc, PPSMC_MSG_GetEnabledSmuFeatures, 0,
	    &resp, &lo);
	if (err == 0 && resp == PPSMC_RESULT_OK)
		err = rdna2_smu_msg_out(sc, PPSMC_MSG_GetEnabledSmuFeatures, 1,
		    &resp, &hi);
	sx_xunlock(&sc->smu_sx);
	device_printf(sc->dev, "gfxoff: SMU features %#010x%08x (%d); GFXOFF "
	    "%s; RLC_PG_CNTL %#x RLC_SRM_CNTL %#x\n", hi, lo, err,
	    (hi >> (FEATURE_GFXOFF_BIT - 32)) & 1 ? "enabled" : "NOT enabled",
	    gc1_r(sc, RLC_PG_CNTL), gc1_r(sc, RLC_SRM_CNTL));
	if (err != 0 || resp != PPSMC_RESULT_OK ||
	    ((hi >> (FEATURE_GFXOFF_BIT - 32)) & 1) == 0)
		return (ENXIO);
	/* kenv hw.atrium_rdna2.gfxoff_cg=0 leaves clock gating off. */
	sc->gfxoff_cg = 1;
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_cg", &sc->gfxoff_cg);
	sc->gfxoff_test = 0;
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_test", &sc->gfxoff_test);
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_act", &sc->ga_act);
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_at", &sc->ga_at);
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_act_d1", &sc->ga_delay[0]);
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_act_d2", &sc->ga_delay[1]);
	sc->ga_delay[0] = MIN(MAX(sc->ga_delay[0], 0), 200000);
	sc->ga_delay[1] = MIN(MAX(sc->ga_delay[1], 0), 200000);
	sc->ga_hyst = 0;
	TUNABLE_INT_FETCH("hw.atrium_rdna2.gfxoff_hyst", &sc->ga_hyst);
	sc->pg_ons = sc->pg_offs = 0;
	device_printf(sc->dev, "ga: act %#x at %d delays %d %d us\n", sc->ga_act,
	    sc->ga_at, sc->ga_delay[0], sc->ga_delay[1]);
	device_printf(sc->dev, "gfxoff: test %#x cg %d\n", sc->gfxoff_test,
	    sc->gfxoff_cg);
	sx_init(&sc->gfx_sx, "rdna2 gfx");
	TIMEOUT_TASK_INIT(sc->fe_tq, &sc->gfx_allow_task, 0, gfx_allow, sc);
	/* Made now, with GFX up: gfx_ping asks it after every wake. */
	sx_slock(&sc->reset_sx);
	err = rdna2_hq_kiq_ensure(sc);
	sx_sunlock(&sc->reset_sx);
	if (err != 0) {
		device_printf(sc->dev, "gfxoff: no KIQ to ask after a wake "
		    "(%d); left off\n", err);
		return (err);
	}
	rdna2_gfxoff_rlc(sc, true);
	device_printf(sc->dev, "gfxoff: RLC power gating on (RLC_PG_CNTL %#x "
	    "RLC_SRM_CNTL %#x RLC_PG_DELAY_3 %#x); clock gating %s "
	    "(RLC_CGTT_MGCG_OVERRIDE %#x RLC_CGCG_CGLS_CTRL %#x)\n",
	    gc1_r(sc, RLC_PG_CNTL), gc1_r(sc, RLC_SRM_CNTL),
	    gc1_r(sc, RLC_PG_DELAY_3), sc->gfxoff_cg ? "on" : "off",
	    gc1_r(sc, RLC_CGTT_MGCG_OVERRIDE), gc1_r(sc, RLC_CGCG_CGLS_CTRL));
	sc->gfx_holds = 0;
	sc->gfxoff_on = true;
	sx_xlock(&sc->gfx_sx);
	taskqueue_enqueue_timeout(sc->fe_tq, &sc->gfx_allow_task,
	    MAX(1, GFX_ALLOW_DELAY_MS * hz / 1000));
	sx_xunlock(&sc->gfx_sx);
	return (0);
}

/* GFX up for good, RLC power gating off; before the client node goes. */
void
rdna2_gfxoff_stop(struct rdna2_softc *sc)
{
	if (!sc->gfxoff_on)
		return;
	rdna2_gfx_get(sc);		/* up, and no allow can follow */
	while (taskqueue_cancel_timeout(sc->fe_tq, &sc->gfx_allow_task,
	    NULL) != 0)
		taskqueue_drain_timeout(sc->fe_tq, &sc->gfx_allow_task);
	rdna2_gfxoff_rlc(sc, false);
	device_printf(sc->dev, "gfxoff: off; GFXOFF was allowed %u times, "
	    "GFX woken %u times\n", sc->gfxoff_allows, sc->gfxoff_wakes);
	sc->gfxoff_on = false;
	sx_destroy(&sc->gfx_sx);
}
