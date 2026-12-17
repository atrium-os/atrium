/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * smu.c — stage 3d of the silicon bring-up (docs/spec/r9700-bare-metal.md
 * §4.3): bring the SMU's power-management firmware (PMFW) to the state
 * amdgpu's smu_hw_init leaves it in before GFX waits for RLC autoload.
 * Opt-in and test-only: runs from the base attach on silicon only with the
 * kenv hw.atrium_gpu.smu_init=1, and the attach still refuses afterwards.
 *
 * Interface: the MP1 message mailbox as Linux's MIT-licensed smu_cmn.c and
 * smu_v14_0.c / smu_v14_0_2_ppt.c drive it (offsets mp_14_0_2_offset.h,
 * message ids smu_v14_0_2_ppsmc.h). Selected by MP1's discovered version
 * (14.x). Protocol: wait for the previous response (C2PMSG_90 != 0), clear
 * it, write the argument (C2PMSG_82), write the message id (C2PMSG_66),
 * poll C2PMSG_90: 1 = OK, 0xFE unknown, 0xFD bad prerequisite, 0xFF failed.
 * Output arguments come back in C2PMSG_82.
 *
 * Rules from docs/spec/gpu-power-management.md: only the allowlisted
 * messages below can be sent; protection features must be running; a bad
 * answer or timeout stops all SMU traffic; the PMFW's own idle policy
 * (GfxOff allowed) is handed back at the end.
 *
 * Vendor-neutral split (spec §2, §8): everything SMU-generation-specific
 * (mailbox registers, message ids, required feature bits, table ids) is a
 * row of smu_gens[], picked by MP1's discovered version; the metrics
 * layout is picked by the PMFW's driver interface version in Rust
 * (rs/smu_metrics.rs) and comes out as the neutral telemetry record
 * (rs/power.rs). An MP1 version with no row gets no messages at all; a
 * driver interface with no layout gets no decoded telemetry.
 *
 * Sequence (smu_hw_init / smu_smc_hw_setup for 14.0.2/3, no SCPM writes):
 * TestMessage, GetSmuVersion, GetDriverIfVersion, SetDriverDramAddr (a VRAM
 * buffer for later table transfers), RunDcBtc, SetAllowedFeaturesMask (all,
 * as smu_v14_0_2_init_allowed_features; refused under SCPM, then skipped as
 * amdgpu does), EnableAllSmuFeatures; then, for
 * bring-up, DisallowGfxOff so GC registers stay readable, report the RLC,
 * read the metrics table twice, and AllowGfxOff again.
 */
#include "atrium_gpu_amd.h"

#include <sys/priv.h>
#include <sys/sbuf.h>
#include <sys/sx.h>
#include <sys/sysctl.h>
#include <sys/taskqueue.h>
#include <dev/pci/pcireg.h>
#include <dev/pci/pcivar.h>

#define SMU_RESP_OK		0x01
#define SMU_RESP_BAD_PREREQ	0xfd
#define SMU_WAIT_US		2000000

/*
 * The allowlist (docs/spec/gpu-power-management.md §2 rule 1, §3): the only
 * messages this driver can express. smu_send() takes one of these, never a
 * raw id, and looks its id up in the SMU generation's row; adding a message
 * is a spec change.
 */
enum amd_smu_msg {
	SMU_TEST,
	SMU_GET_VERSION,
	SMU_GET_DRIVER_IF,
	SMU_SET_DRIVER_ADDR_HI,
	SMU_SET_DRIVER_ADDR_LO,
	SMU_RUN_DC_BTC,
	SMU_SET_ALLOWED_HI,
	SMU_SET_ALLOWED_LO,
	SMU_ENABLE_ALL,
	SMU_GET_RUNNING_LO,
	SMU_GET_RUNNING_HI,
	SMU_TABLE_SMU2DRAM,
	SMU_ALLOW_GFXOFF,
	SMU_DISALLOW_GFXOFF,
	SMU_SET_WORKLOAD_MASK,
	SMU_SET_SOFT_MIN_BY_FREQ,
	SMU_SET_SOFT_MAX_BY_FREQ,
	SMU_GET_MIN_DPM_FREQ,
	SMU_GET_MAX_DPM_FREQ,
	SMU_PREPARE_MP1_FOR_UNLOAD,
	SMU_SET_PPT_LIMIT,
	SMU_GET_PPT_LIMIT,
	SMU_NMSG
};
static const char *const smu_msg_names[SMU_NMSG] = {
	[SMU_TEST] = "TestMessage",
	[SMU_GET_VERSION] = "GetSmuVersion",
	[SMU_GET_DRIVER_IF] = "GetDriverIfVersion",
	[SMU_SET_DRIVER_ADDR_HI] = "SetDriverDramAddrHigh",
	[SMU_SET_DRIVER_ADDR_LO] = "SetDriverDramAddrLow",
	[SMU_RUN_DC_BTC] = "RunDcBtc",
	[SMU_SET_ALLOWED_HI] = "SetAllowedFeaturesMaskHigh",
	[SMU_SET_ALLOWED_LO] = "SetAllowedFeaturesMaskLow",
	[SMU_ENABLE_ALL] = "EnableAllSmuFeatures",
	[SMU_GET_RUNNING_LO] = "GetRunningSmuFeaturesLow",
	[SMU_GET_RUNNING_HI] = "GetRunningSmuFeaturesHigh",
	[SMU_TABLE_SMU2DRAM] = "TransferTableSmu2Dram",
	[SMU_ALLOW_GFXOFF] = "AllowGfxOff",
	[SMU_DISALLOW_GFXOFF] = "DisallowGfxOff",
	[SMU_SET_WORKLOAD_MASK] = "SetWorkloadMask",
	[SMU_SET_SOFT_MIN_BY_FREQ] = "SetSoftMinByFreq",
	[SMU_SET_SOFT_MAX_BY_FREQ] = "SetSoftMaxByFreq",
	[SMU_GET_MIN_DPM_FREQ] = "GetMinDpmFreq",
	[SMU_GET_MAX_DPM_FREQ] = "GetMaxDpmFreq",
	[SMU_PREPARE_MP1_FOR_UNLOAD] = "PrepareMp1ForUnload",
	[SMU_SET_PPT_LIMIT] = "SetPptLimit",
	[SMU_GET_PPT_LIMIT] = "GetPptLimit",
};

/*
 * One SMU generation: what differs between MP1 versions. A message id of 0
 * means the generation has no such message, and smu_send() refuses it.
 */
struct smu_gen {
	uint8_t		mp1_major, mp1_minor, mp1_rev_min, mp1_rev_max;
	const char	*name;
	/* Mailbox, dword offsets in MP1 segment 1. */
	uint32_t	reg_msg, reg_arg, reg_resp;
	uint16_t	msg[SMU_NMSG];
	/*
	 * Debug mailbox (no response handshake), used for one thing: the
	 * ASIC reset that puts the card back in its post-POST state on
	 * detach (spec A3.6). 0 = the generation has none.
	 */
	uint32_t	reg_dbg_param, reg_dbg_msg, reg_dbg_resp;
	uint16_t	dbg_mode1_reset;
	/* Features that must be running before the GPU is used (spec §4). */
	uint64_t	required;
	uint32_t	table_metrics;
};

static const struct smu_gen smu_gens[] = {
	{
		/*
		 * SMU 14.0.2 / 14.0.3 (RDNA4): smu_v14_0_2_ppsmc.h ids,
		 * mp_14_0_2_offset.h C2PMSG_66/82/90, required features from
		 * smu14_driver_if_v14_0.h: FW_DSTATE 17, THROTTLERS 23,
		 * VR0HOT 27, FW_CTF 28, FAN_CONTROL 29, MEM_TEMP_READ 46.
		 */
		.mp1_major = 14, .mp1_minor = 0, .mp1_rev_min = 2,
		.mp1_rev_max = 3, .name = "SMU 14.0.2/3",
		.reg_msg = 0x82, .reg_arg = 0x92, .reg_resp = 0x9a,
		/* C2PMSG_53/75/54; DEBUGSMC_MSG_Mode1Reset (smu_v14_0_2_ppt.c). */
		.reg_dbg_param = 0x75, .reg_dbg_msg = 0x8b, .reg_dbg_resp = 0x76,
		.dbg_mode1_reset = 2,
		.msg = {
			[SMU_TEST] = 0x01,
			[SMU_GET_VERSION] = 0x02,
			[SMU_GET_DRIVER_IF] = 0x03,
			[SMU_SET_DRIVER_ADDR_HI] = 0x0e,
			[SMU_SET_DRIVER_ADDR_LO] = 0x0f,
			[SMU_RUN_DC_BTC] = 0x36,
			[SMU_SET_ALLOWED_HI] = 0x05,
			[SMU_SET_ALLOWED_LO] = 0x04,
			[SMU_ENABLE_ALL] = 0x06,
			[SMU_GET_RUNNING_LO] = 0x0c,
			[SMU_GET_RUNNING_HI] = 0x0d,
			[SMU_TABLE_SMU2DRAM] = 0x12,
			[SMU_ALLOW_GFXOFF] = 0x28,
			[SMU_DISALLOW_GFXOFF] = 0x29,
			[SMU_SET_WORKLOAD_MASK] = 0x24,
			[SMU_SET_SOFT_MIN_BY_FREQ] = 0x19,
			[SMU_SET_SOFT_MAX_BY_FREQ] = 0x1a,
			[SMU_GET_MIN_DPM_FREQ] = 0x1d,
			[SMU_GET_MAX_DPM_FREQ] = 0x1e,
			[SMU_PREPARE_MP1_FOR_UNLOAD] = 0x2e,
			[SMU_SET_PPT_LIMIT] = 0x32,
			[SMU_GET_PPT_LIMIT] = 0x33,
		},
		.required = (1ull << 17) | (1ull << 23) | (1ull << 27) |
		    (1ull << 28) | (1ull << 29) | (1ull << 46),
		.table_metrics = 5,
	},
};

static const struct smu_gen *
smu_gen_find(const struct atrium_amd_softc *sc)
{
	size_t i;

	if (!sc->ip.mp1.present)
		return (NULL);
	for (i = 0; i < nitems(smu_gens); i++) {
		const struct smu_gen *g = &smu_gens[i];

		if (sc->ip.mp1.major == g->mp1_major &&
		    sc->ip.mp1.minor == g->mp1_minor &&
		    sc->ip.mp1.rev >= g->mp1_rev_min &&
		    sc->ip.mp1.rev <= g->mp1_rev_max)
			return (g);
	}
	return (NULL);
}

CTASSERT(sizeof(struct atrium_gpu_power_telemetry) == 40);
CTASSERT(sizeof(struct atrium_gpu_power_limits) == 12);
CTASSERT(sizeof(struct atrium_gpu_power_levers) == 16);
size_t	atrium_amd_smu_metrics_len(uint32_t ifver);		/* Rust */
int	atrium_amd_smu_metrics(const uint8_t *b, size_t len, uint32_t ifver,
	    struct atrium_gpu_power_telemetry *out);		/* Rust */
#define SMU_METRICS_MAX		512

/* One sender, one state: after a bad answer nothing more is sent (rule 4). */
struct smu_link {
	struct atrium_amd_softc *sc;
	const struct smu_gen *gen;
	bool failed;
};

/* MMHUB 4.x FB location (as psp.c), and the SMU driver table in VRAM. */
#define MMHUB4_FB_LOCATION_BASE	0x554
#define MMHUB4_FB_BASE_MASK	0x00ffffffu
#define SMU_TABLE_VRAM_OFF	(84u << 20)
#define SMU_TABLE_SIZE		(1u << 20)

/* GC 12.x (gc_12_0_0_offset.h). */
#define GC12_GB_ADDR_CONFIG		0x13de	/* seg 0 */
#define GC12_CP_STAT			0x0f40	/* seg 0 */
#define GC12_RLC_RLCS_BOOTLOAD_STATUS	0x4e7c	/* seg 1 */
#define GC12_BOOTLOAD_COMPLETE		0x80000000u
#define GC_WAIT_US			2000000

static bus_size_t
smu_reg(struct atrium_amd_softc *sc, uint32_t dw)
{
	return (((bus_size_t)sc->ip.mp1.base[1] + dw) * 4);
}

static uint32_t
smu_poll(struct smu_link *l)
{
	struct atrium_amd_softc *sc = l->sc;
	uint32_t v = 0;
	int us;

	for (us = 0; us < SMU_WAIT_US; us += 10) {
		v = amd_mmio_read32(sc, smu_reg(sc, l->gen->reg_resp));
		if (v != 0)
			break;
		DELAY(10);
	}
	return (v);
}

/*
 * Send allowlisted message `m`. Returns the raw response; *out gets
 * C2PMSG_82 after an OK. `bad_prereq_ok`: 0xFD is an expected answer here
 * (SetAllowedFeaturesMask under SCPM) and does not fail the link. Any other
 * non-OK answer or a timeout marks the link failed: later calls send nothing
 * and return 0, and the PMFW is left in its own control.
 */
static uint32_t
smu_send_ex(struct smu_link *l, enum amd_smu_msg m, uint32_t arg,
    uint32_t *out, bool bad_prereq_ok, bool quiet)
{
	struct atrium_amd_softc *sc = l->sc;
	uint32_t resp;
	bool expected_ok;

	if (l->failed || m >= SMU_NMSG)
		return (0);
	if (l->gen->msg[m] == 0) {
		device_printf(sc->dev, "smu: %s has no %s; not sent\n",
		    l->gen->name, smu_msg_names[m]);
		return (0);
	}
	resp = smu_poll(l);
	if (resp == 0) {
		device_printf(sc->dev, "smu: %s: previous message never "
		    "answered; link failed, PMFW left alone\n", smu_msg_names[m]);
		l->failed = true;
		return (0);
	}
	amd_mmio_write32(sc, smu_reg(sc, l->gen->reg_resp), 0);
	amd_mmio_write32(sc, smu_reg(sc, l->gen->reg_arg), arg);
	amd_mmio_write32(sc, smu_reg(sc, l->gen->reg_msg), l->gen->msg[m]);
	resp = smu_poll(l);
	if (resp == SMU_RESP_OK && out != NULL)
		*out = amd_mmio_read32(sc, smu_reg(sc, l->gen->reg_arg));
	expected_ok = resp == SMU_RESP_OK ||
	    (resp == SMU_RESP_BAD_PREREQ && bad_prereq_ok);
	if (!quiet || !expected_ok) {
		device_printf(sc->dev, "smu: %-26s arg %#010x: resp %#x%s",
		    smu_msg_names[m], arg, resp,
		    resp == 0 ? " (timeout)" : "");
		if (resp == SMU_RESP_OK && out != NULL)
			printf(", out %#x", *out);
		printf("\n");
	}
	if (!expected_ok) {
		device_printf(sc->dev, "smu: link failed; no further messages, "
		    "PMFW left in its own control\n");
		l->failed = true;
	}
	return (resp);
}

static uint32_t
smu_send(struct smu_link *l, enum amd_smu_msg m, uint32_t arg, uint32_t *out,
    bool bad_prereq_ok)
{
	return (smu_send_ex(l, m, arg, out, bad_prereq_ok, false));
}

static bool
gc_ok(struct atrium_amd_softc *sc, u_int seg, uint32_t dw)
{
	return (sc->ip.gc.nbase > seg &&
	    ((bus_size_t)sc->ip.gc.base[seg] + dw) * 4 + 4 <=
	    rman_get_size(sc->regs));
}

static uint32_t
gc_rd(struct atrium_amd_softc *sc, u_int seg, uint32_t dw)
{
	return (amd_mmio_read32(sc, ((bus_size_t)sc->ip.gc.base[seg] + dw) * 4));
}

static void
gc_report(struct atrium_amd_softc *sc, const char *when)
{
	device_printf(sc->dev, "smu: %s: GB_ADDR_CONFIG %#x, RLC bootload "
	    "status %#x, CP_STAT %#x\n", when,
	    gc_rd(sc, 0, GC12_GB_ADDR_CONFIG),
	    gc_rd(sc, 1, GC12_RLC_RLCS_BOOTLOAD_STATUS),
	    gc_rd(sc, 0, GC12_CP_STAT));
}

static uint64_t
smu_features(struct smu_link *l)
{
	uint32_t lo = 0, hi = 0;

	(void)smu_send(l, SMU_GET_RUNNING_LO, 0, &lo, false);
	(void)smu_send(l, SMU_GET_RUNNING_HI, 0, &hi, false);
	device_printf(l->sc->dev, "smu: running features %#010x%08x\n", hi, lo);
	return ((uint64_t)hi << 32 | lo);
}

/*
 * TransferTableSmu2Dram(SMU_METRICS) into the driver table, read it through
 * BAR0, hand it to the Rust decoder (layout by driver interface version,
 * range-checked; untrusted bytes), which returns the neutral telemetry
 * record. Returns true if `t` holds a sample.
 */
static bool
smu_metrics(struct smu_link *l, struct resource *vram, uint32_t ifver,
    bool dump, bool log, struct atrium_gpu_power_telemetry *t)
{
	struct atrium_amd_softc *sc = l->sc;
	uint8_t b[SMU_METRICS_MAX];
	size_t len = atrium_amd_smu_metrics_len(ifver);
	int r, i;

	if (len == 0 || len > sizeof(b)) {
		device_printf(sc->dev, "smu: telemetry unavailable: no metrics "
		    "layout for driver interface %#x\n", ifver);
		return (false);
	}
	if (smu_send_ex(l, SMU_TABLE_SMU2DRAM, l->gen->table_metrics, NULL,
	    false, !log) != SMU_RESP_OK)
		return (false);
	bus_read_region_1(vram, SMU_TABLE_VRAM_OFF, b, len);
	if (dump) {
		/* Raw once, to check the layout by eye. */
		for (i = 0; i < (int)len; i += 32)
			device_printf(sc->dev, "smu: metrics +%3d: %*D\n", i,
			    (int)MIN(32, len - i), b + i, " ");
	}
	r = atrium_amd_smu_metrics(b, len, ifver, t);
	if (r < 0) {
		device_printf(sc->dev, "smu: telemetry unavailable (%s %d; "
		    "driver interface %#x)\n", r <= -10 ?
		    "implausible field" : "decode error", r <= -10 ? -r - 10 :
		    -r, ifver);
		return (false);
	}
	if (log)
		device_printf(sc->dev, "smu: telemetry #%u: edge %u C, hotspot %u C, "
		    "mem %u C, VR %u C; power %u W of %u W limit, board %u W; fan "
		    "%u rpm (%u%%); gfx %u MHz (tgt %u, pre %u), mem %u MHz, gfx busy %u%%; throttle "
		    "%#x (ids %#x)\n", t->sample, t->edge_c, t->hotspot_c,
		    t->mem_c, t->vr_c, t->power_w, t->power_limit_w,
		    t->board_power_w, t->fan_rpm, t->fan_pct, t->gfx_mhz,
		    t->gfx_target_mhz, t->gfx_preds_mhz,
		    t->mem_mhz, t->gfx_busy_pct, t->throttle,
		    t->vendor_throttle);
	return (true);
}

/*
 * Up to `n` telemetry samples 1 s apart, labelled. Returns true as soon as
 * one shows the card idle (spec A3.9: idle is proven, not assumed).
 */
static bool
smu_sample(struct smu_link *l, struct resource *vram, uint32_t ifver, int n,
    const char *label)
{
	struct atrium_gpu_power_telemetry t;
	int i;

	for (i = 0; i < n && !l->failed; i++) {
		if (i > 0)
			pause("smumet", hz);
		device_printf(l->sc->dev, "smu: sample [%s] %d/%d\n", label,
		    i + 1, n);
		if (!smu_metrics(l, vram, ifver, false, true, &t))
			continue;
		if (!atrium_gpu_power_idle_suspicious(&t))
			return (true);
		device_printf(l->sc->dev, "smu: busy or at the power limit "
		    "with no work queued\n");
	}
	return (false);
}

/*
 * The checks every SMU user makes (generation table, register windows, an
 * MMHUB 4 and GC 12 to talk about), then BAR0 for the driver table. On 0,
 * *vramp is the BAR (release with rid *ridp) and *mcp the table's MC address.
 */
static int
smu_open(struct atrium_amd_softc *sc, struct smu_link *l,
    struct resource **vramp, int *ridp, uint64_t *mcp)
{
	bus_size_t lim = rman_get_size(sc->regs);
	struct resource *vram;
	uint64_t fb_base;
	int rid;

	*vramp = NULL;
	l->sc = sc;
	l->failed = false;
	l->gen = smu_gen_find(sc);
	if (l->gen == NULL || sc->ip.mp1.nbase < 2 ||
	    smu_reg(sc, l->gen->reg_msg) + 4 > lim ||
	    smu_reg(sc, l->gen->reg_arg) + 4 > lim ||
	    smu_reg(sc, l->gen->reg_resp) + 4 > lim) {
		device_printf(sc->dev, "smu: SMU %u.%u.%u: no generation "
		    "table for it; not touching it\n", sc->ip.mp1.major,
		    sc->ip.mp1.minor, sc->ip.mp1.rev);
		return (ENOTSUP);
	}
	if (!sc->ip.mmhub.present || sc->ip.mmhub.major != 4 ||
	    ((bus_size_t)sc->ip.mmhub.base[0] + MMHUB4_FB_LOCATION_BASE) * 4 +
	    4 > lim)
		return (ENOTSUP);
	if (!sc->ip.gc.present || sc->ip.gc.major != 12 ||
	    !gc_ok(sc, 0, GC12_GB_ADDR_CONFIG) ||
	    !gc_ok(sc, 1, GC12_RLC_RLCS_BOOTLOAD_STATUS))
		return (ENOTSUP);
	rid = PCIR_BAR(0);
	vram = bus_alloc_resource_any(sc->dev, SYS_RES_MEMORY, &rid, RF_ACTIVE);
	if (vram == NULL ||
	    rman_get_size(vram) < SMU_TABLE_VRAM_OFF + SMU_TABLE_SIZE) {
		device_printf(sc->dev, "smu: BAR0 (VRAM window) unusable\n");
		if (vram != NULL)
			bus_release_resource(sc->dev, SYS_RES_MEMORY, rid, vram);
		return (ENXIO);
	}
	fb_base = (uint64_t)(amd_mmio_read32(sc,
	    ((bus_size_t)sc->ip.mmhub.base[0] + MMHUB4_FB_LOCATION_BASE) * 4) &
	    MMHUB4_FB_BASE_MASK) << 24;
	*mcp = fb_base + SMU_TABLE_VRAM_OFF;
	*vramp = vram;
	*ridp = rid;
	return (0);
}

/*
 * Start the SMU (spec §4.3) and prove the card idle (A3.9): test messages,
 * the driver table, the features (GC powers up; needs gc_up_ok), the
 * required protections, then the GC idle sequence, AllowGfxOff and an idle
 * telemetry sample within 5 s. Leaves GfxOff allowed. *ifverp gets the
 * driver interface version for metrics. 0 only if the card was proven idle.
 */
static int
smu_start(struct smu_link *lp, struct resource *vram, uint64_t mc,
    uint32_t *ifverp)
{
	struct atrium_amd_softc *sc = lp->sc;
	struct atrium_gpu_power_telemetry t;
	uint64_t feat;
	uint32_t v, ifver = 0;
	int us, r, err = 0, gc_up_ok = 0, gfx_cg;

#define	SEND(m, a, o)	smu_send(lp, (m), (a), (o), false)
	device_printf(sc->dev, "smu: SMU %u.%u.%u, response register %#x\n",
	    sc->ip.mp1.major, sc->ip.mp1.minor, sc->ip.mp1.rev,
	    amd_mmio_read32(sc, smu_reg(sc, lp->gen->reg_resp)));
	gc_report(sc, "before");

	if (SEND(SMU_TEST, 0, &v) != SMU_RESP_OK ||
	    SEND(SMU_GET_VERSION, 0, &v) != SMU_RESP_OK ||
	    SEND(SMU_GET_DRIVER_IF, 0, &ifver) != SMU_RESP_OK) {
		err = EIO;
		return (err);
	}
	bus_set_region_4(vram, SMU_TABLE_VRAM_OFF, 0, SMU_TABLE_SIZE / 4);
	if (SEND(SMU_SET_DRIVER_ADDR_HI, (uint32_t)(mc >> 32), NULL) !=
	    SMU_RESP_OK ||
	    SEND(SMU_SET_DRIVER_ADDR_LO, (uint32_t)mc, NULL) != SMU_RESP_OK) {
		err = EIO;
		return (err);
	}
	feat = smu_features(lp);
	if (lp->failed) {
		err = EIO;
		return (err);
	}
	/*
	 * Enabling the features powers GC up. Until the driver can bring GC
	 * back to idle itself (power P2), that leaves the card at full clock
	 * and its power limit with nothing running: the R9700 on 2026-11-12
	 * sat at 299 W, hotspot 98 C, until it was powered off. So it takes
	 * a second, explicit opt-in.
	 */
	TUNABLE_INT_FETCH("hw.atrium_gpu.gc_up_ok", &gc_up_ok);
	if (feat == 0 && !gc_up_ok) {
		device_printf(sc->dev, "smu: features not running; enabling "
		    "them powers GC up and the driver cannot idle it yet "
		    "(power P2). Not enabling (hw.atrium_gpu.gc_up_ok=0)\n");
		return (ECANCELED);	/* GC not up: nothing to attach to */
	}
	if (feat == 0) {
		/* First start this boot: amdgpu's smc_hw_setup order. */
		if (SEND(SMU_RUN_DC_BTC, 0, NULL) != SMU_RESP_OK) {
			err = EIO;
			return (err);
		}
		/*
		 * Under SCPM the PSP owns the feature mask and the PMFW
		 * refuses the driver's with 0xFD; amdgpu skips it then.
		 */
		v = smu_send(lp, SMU_SET_ALLOWED_HI, 0xffffffff, NULL, true);
		if (v == SMU_RESP_OK)
			v = smu_send(lp, SMU_SET_ALLOWED_LO, 0xffffffff,
			    NULL, true);
		if (v == SMU_RESP_BAD_PREREQ)
			device_printf(sc->dev, "smu: allowed mask refused: "
			    "SCPM, the PSP owns it\n");
		if (lp->failed ||
		    SEND(SMU_ENABLE_ALL, 0, NULL) != SMU_RESP_OK) {
			err = EIO;
			return (err);
		}
		feat = smu_features(lp);
	} else
		device_printf(sc->dev, "smu: features already running this "
		    "boot; not enabling again\n");
	if ((feat & lp->gen->required) != lp->gen->required) {
		device_printf(sc->dev, "smu: required protection features "
		    "missing (%#jx of %#jx); refusing the GPU\n",
		    (uintmax_t)(feat & lp->gen->required),
		    (uintmax_t)lp->gen->required);
		err = EIO;
		return (err);
	}
	device_printf(sc->dev, "smu: protection features running (thermal "
	    "trip, throttlers, fan, VR hot, memory temperature)\n");

	/* Bring-up only: keep GC readable while we look at it. */
	(void)SEND(SMU_DISALLOW_GFXOFF, 0, NULL);
	for (us = 0; us < GC_WAIT_US; us += 100) {
		if ((gc_rd(sc, 1, GC12_RLC_RLCS_BOOTLOAD_STATUS) &
		    GC12_BOOTLOAD_COMPLETE) && gc_rd(sc, 0, GC12_CP_STAT) == 0)
			break;
		DELAY(100);
	}
	device_printf(sc->dev, "smu: RLC autoload %s after %d us\n",
	    us < GC_WAIT_US ? "complete" : "NOT complete", us);
	gc_report(sc, "after");

	/*
	 * Telemetry, read only (spec §4). Nothing is queued here, so a busy
	 * or limit-bound card is reported (§A5 idle check).
	 */
	(void)smu_metrics(lp, vram, ifver, true, true, &t);
	pause("smumet", hz);
	(void)smu_sample(lp, vram, ifver, 1, "GC up, no idle setup");

	/*
	 * Spec A3.9: GC was powered up, so the family's idle sequence runs
	 * (gc_idle_gens[] in gfx12_pm.c, by GC version), GfxOff is allowed,
	 * and telemetry must show the card idle within 5 s. A family with
	 * no sequence, or a card that does not go idle, is refused; detach
	 * then resets it to post-POST. hw.atrium_gpu.gfx_cg=0 skips the
	 * sequence (diagnosis only; the check still runs and refuses).
	 */
	gfx_cg = 1;
	TUNABLE_INT_FETCH("hw.atrium_gpu.gfx_cg", &gfx_cg);
	if (!lp->failed) {
		r = gfx_cg ? amd_gc_idle_enter(sc) : ECANCELED;

		if (r != 0)
			device_printf(sc->dev, "gfx: no idle sequence run "
			    "(%d)\n", r);
		(void)SEND(SMU_ALLOW_GFXOFF, 0, NULL);
		if (smu_sample(lp, vram, ifver, 5, "idle check"))
			device_printf(sc->dev, "smu: card proven idle\n");
		else {
			device_printf(sc->dev, "smu: could not prove the card "
			    "idle within 5 s (spec A3.9); refusing it\n");
			err = EIO;
		}
		amd_gfx12_pm_report(sc, "end");
	}

	*ifverp = ifver;
	/*
	 * Not GB_ADDR_CONFIG here: with GfxOff allowed GC is off and reads 0
	 * (box run 44649060 refused a healthy card that way).
	 */
	if (err == 0 && lp->failed)
		err = EIO;
	return (err);
#undef SEND
}

int
amd_smu_init(struct atrium_amd_softc *sc)
{
	struct resource *vram = NULL;
	uint64_t mc;
	struct smu_link link;
	uint32_t ifver = 0;
	int rid, us, r, err = 0, gmc = 0, ih = 0, gfx = 0, gfx_r = -1, mes = 0;

#define	SEND(m, a, o)	smu_send(&link, (m), (a), (o), false)
	err = smu_open(sc, &link, &vram, &rid, &mc);
	if (err != 0)
		return (err);
	err = smu_start(&link, vram, mc, &ifver);
	if (err != 0)
		goto out;

	/*
	 * Stage 4a (kenv hw.atrium_gpu.gmc=1): hubs + GART, with GC held
	 * powered for the GFXHUB writes (scoped: always re-allowed), then
	 * the idle check again. Undone before the detach reset.
	 */
	TUNABLE_INT_FETCH("hw.atrium_gpu.gmc", &gmc);
	if (gmc && err == 0 && !link.failed) {
		struct amd_gart gt;

		(void)SEND(SMU_DISALLOW_GFXOFF, 0, NULL);
		for (us = 0; us < GC_WAIT_US && gc_rd(sc, 0,
		    GC12_GB_ADDR_CONFIG) == 0; us += 100)
			DELAY(100);
		r = amd_gmc12_gart_enable(sc, vram, &gt);
		device_printf(sc->dev, "gmc: stage 4a: %d\n", r);
		/* Stage 4c (kenv hw.atrium_gpu.gfx=1): GFX setup, CP halted. */
		TUNABLE_INT_FETCH("hw.atrium_gpu.gfx", &gfx);
		if (gfx && r == 0) {
			gfx_r = amd_gfx12_setup(sc);
			device_printf(sc->dev, "gfx12: stage 4c: %d\n", gfx_r);
		}
		/*
		 * Stage 4d (kenv hw.atrium_gpu.mes=1, needs 4c): MES up and
		 * answering, run inside the IH test (4b) when that is on so
		 * MES's fence interrupts prove the IH write path.
		 */
		TUNABLE_INT_FETCH("hw.atrium_gpu.mes", &mes);
		if (mes && !(gfx && gfx_r == 0)) {
			device_printf(sc->dev, "mes: stage 4d needs stage 4c "
			    "(hw.atrium_gpu.gfx=1) to pass; skipped\n");
			mes = 0;
		}
		/* Stage 4b (kenv hw.atrium_gpu.ih=1): IH ring 0 + MSI. */
		TUNABLE_INT_FETCH("hw.atrium_gpu.ih", &ih);
		if (ih && r == 0)
			(void)amd_ih7_test(sc, &gt, mes ? amd_mes12_test : NULL);
		else if (mes && r == 0)
			(void)amd_mes12_test(sc, &gt);
		amd_gmc12_gart_disable(&gt);
		(void)SEND(SMU_ALLOW_GFXOFF, 0, NULL);
		if (smu_sample(&link, vram, ifver, 5, "idle after stage 4"))
			device_printf(sc->dev, "smu: card proven idle after "
			    "stage 4\n");
		else {
			device_printf(sc->dev, "smu: not idle after stage "
			    "4; refusing\n");
			err = EIO;
		}
	}

	/* Hand back the PMFW's own idle policy (rule 6). */
	(void)SEND(SMU_ALLOW_GFXOFF, 0, NULL);
	if (link.failed && err == 0)
		err = EIO;
#undef SEND
out:
	if (vram != NULL)
		bus_release_resource(sc->dev, SYS_RES_MEMORY, rid, vram);
	return (err);
}

/*
 * Mode 1 reset (spec A3.6, B1): the whole ASIC but the PCIe link goes back
 * to its post-POST state: PSP bootloader waiting, no sOS, no IP firmware,
 * GC off, PMFW from the board's own ROM. That is the state the card idled
 * in before the driver touched it, so it is how the driver leaves the card
 * on detach whenever it went past read-only (amdgpu's reset method for MP1
 * 14.0.2/3, amdgpu_device_mode1_reset + smu_v14_0_2_mode1_reset):
 * save config space, bus master off, debug message Mode1Reset, 1 s with no
 * MMIO, restore config space, wait for the PSP bootloader and for the
 * memory size register to read back.
 */
int
amd_smu_mode1_reset(struct atrium_amd_softc *sc)
{
	const struct smu_gen *g = smu_gen_find(sc);
	bus_size_t lim = rman_get_size(sc->regs), memsize;
	uint32_t sos = 0, v = 0;
	int us, err;

	if (g == NULL || g->dbg_mode1_reset == 0 || sc->ip.mp1.nbase < 2 ||
	    smu_reg(sc, g->reg_dbg_msg) + 4 > lim ||
	    smu_reg(sc, g->reg_dbg_param) + 4 > lim ||
	    smu_reg(sc, g->reg_dbg_resp) + 4 > lim ||
	    !sc->ip.nbif.present || sc->ip.nbif.nbase < 3) {
		device_printf(sc->dev, "smu: no mode 1 reset known for SMU "
		    "%u.%u.%u\n", sc->ip.mp1.major, sc->ip.mp1.minor,
		    sc->ip.mp1.rev);
		return (ENOTSUP);
	}
	memsize = ((bus_size_t)sc->ip.nbif.base[2] + 0xc3) * 4; /* RCC_CONFIG_MEMSIZE */
	if (memsize + 4 > lim)
		return (ENOTSUP);

	/* No TLB invalidation reaches the card until its GART is back. */
	amd_gmc12_cold();
	device_printf(sc->dev, "smu: mode 1 reset (card back to its "
	    "post-POST state)\n");
	pci_save_state(sc->dev);
	pci_disable_busmaster(sc->dev);
	amd_mmio_write32(sc, smu_reg(sc, g->reg_dbg_param), 0);
	amd_mmio_write32(sc, smu_reg(sc, g->reg_dbg_msg), g->dbg_mode1_reset);
	amd_mmio_write32(sc, smu_reg(sc, g->reg_dbg_resp), 0);
	/* No MMIO while the ASIC resets. */
	pause("smurst", hz);
	pci_restore_state(sc->dev);

	err = amd_psp_wait_bootloader(sc, &sos);
	for (us = 0; err == 0 && us < 2000000; us += 100) {
		v = amd_mmio_read32(sc, memsize);
		if (v != 0xffffffff)
			break;
		DELAY(100);
	}
	if (err == 0 && v == 0xffffffff)
		err = ETIMEDOUT;
	/* Cold is proven too (spec A3.9): no sOS, GC off. */
	if (err == 0 && (sos != 0 || (gc_ok(sc, 0, GC12_GB_ADDR_CONFIG) &&
	    gc_rd(sc, 0, GC12_GB_ADDR_CONFIG) != 0)))
		err = EIO;
	device_printf(sc->dev, "smu: after reset: %s; sOS %#x, memsize %u "
	    "MiB, SMU response %#x, GB_ADDR_CONFIG %#x\n",
	    err == 0 ? "PSP bootloader ready, card cold" : "card NOT back "
	    "to cold (needs a power cycle)", sos, v,
	    amd_mmio_read32(sc, smu_reg(sc, g->reg_resp)),
	    gc_ok(sc, 0, GC12_GB_ADDR_CONFIG) ?
	    gc_rd(sc, 0, GC12_GB_ADDR_CONFIG) : 0);
	return (err);
}

/* ---------------------------------------------------------------------------
 * Stage 5a: the driver attached on silicon (docs/spec/r9700-bare-metal.md
 * §4.5). Attach brings the card up (stages 3-4) and leaves it running: SMU,
 * GART, GFX, IH, MES with a kernel compute queue. GfxOff is allowed while
 * nothing is queued (nothing is, yet). A watcher samples telemetry every
 * 5 s and, if the card is not idle three times running or the hotspot
 * reaches SI_HOT_C, brings everything down and resets the card (A3.7). Detach
 * proves MES survived the time attached (the 4e dispatch again), takes
 * everything down, proves idle, then the mode 1 reset (A3.6).
 */
#define SI_WATCH_SECS		5
#define SI_WATCH_IDLE_SECS	30
#define SI_LOG_EVERY		6	/* log every 6th active sample: 30 s */
#define SI_HOT_C		95
#define SI_BUSY_STRIKES		3

/* MIT smu14_driver_if_v14_0.h WORKLOAD_PPLIB_*_BIT */
#define SMU14_WL_DEFAULT		(1u << 0)
#define SMU14_WL_FULL_SCREEN_3D		(1u << 1)
#define SMU14_WL_POWER_SAVING		(1u << 2)
#define SMU14_WL_COMPUTE		(1u << 5)
#define SMU14_WL_ACTIVE_3D_COMPUTE	(SMU14_WL_FULL_SCREEN_3D | SMU14_WL_COMPUTE)
#define SMU14_WL_ACTIVE_ALL		(SMU14_WL_DEFAULT | SMU14_WL_ACTIVE_3D_COMPUTE)

/* MIT smu14_driver_if_v14_0.h PPCLK_e clock domains */
#define SMU14_PPCLK_GFXCLK		0u
#define SMU14_PPCLK_SOCCLK		1u
#define SMU14_PPCLK_UCLK		2u
#define SMU14_PPCLK_FCLK		3u
#define SMU14_DPM_CLK_MAX_MHZ		10000u

#define SI_GFXOFF_DELAY_DEFAULT_MS	250
#define SI_GFXOFF_DELAY_MAX_MS		1000
#define SI_WORKLOAD_MODE_MAX		4
#define SI_TELEMETRY_STALE_MS		250
#define SI_RESP_LEASES_MAX		16
#define SI_SUBMIT_INACTIVITY_MS		2000

struct amd_si {
	struct atrium_amd_softc *sc;
	struct smu_link link;
	struct resource *vram;
	int vram_rid;
	uint64_t table_mc;
	uint32_t ifver;
	struct amd_gart gt;
	bool gart_up;
	struct amd_ih7 *ih;
	struct mes *mes;
	struct sx lock;			/* one SMU sender (A3.5) */
	u_int reinit_max;		/* SCHED_RESET_BUDGET max resets per window */
	u_int reinit_window_s;		/* SCHED_RESET_BUDGET window (seconds) */
	struct timeout_task watch;
	struct timeout_task gfxoff_task; /* bounded release hysteresis */
	struct timeout_task lease_task;	/* cdevpriv lease TTL expiry */
	struct timeout_task submit_idle_task; /* <= 2 s submit-inactivity drop */
	struct task energy_task;	/* federation posture/cap + thermal IH */
	u_int energy_stopping;
	bool stopping, lost;
	bool dma_off;		/* lost: bus mastering off for good */
	bool gfxoff_pending;		/* AllowGfxOff deferred by hysteresis */
	bool workload_unsupported;	/* PMFW refused SetWorkloadMask (0xfd) */
	bool soft_min_unsupported;	/* PMFW refused SetSoftMinByFreq (0xfd) */
	bool soft_max_unsupported;	/* PMFW refused SetSoftMaxByFreq (0xfd) */
	bool ppt_unsupported;		/* PMFW refused Get/SetPptLimit (0xfd) */
	int gfxoff_delay_ms;		/* 0..=1000 (default 250) */
	int active_workload_mode;	/* 0..=4 (default 2: Compute 0x20) */
	int cgcg_active_disable;	/* 0/1: override CGCG/CGLS while held */
	bool cgcg_disabled;		/* current CGCG/CGLS override state */
	uint32_t workload_mask;		/* last accepted SetWorkloadMask */
	uint32_t gfx_min_mhz, gfx_max_mhz;
	uint32_t socclk_min_mhz, socclk_max_mhz;
	uint32_t uclk_min_mhz, uclk_max_mhz;
	uint32_t fclk_min_mhz, fclk_max_mhz;
	uint32_t cfg_soft_min_gfx_mhz, cfg_soft_min_socclk_mhz;
	uint32_t cfg_soft_min_uclk_mhz, cfg_soft_min_fclk_mhz;
	uint32_t cur_soft_min_gfx_mhz, cur_soft_min_socclk_mhz;
	uint32_t cur_soft_min_uclk_mhz, cur_soft_min_fclk_mhz;
	uint32_t cur_soft_max_gfx_mhz;
	uint32_t ppt_min_w, ppt_default_w, cur_ppt_w;
	sbintime_t last_ppt_change_at;
	uint64_t cached_power_mw;
	uint64_t fed_budget_mw;
	int fed_posture;
	uint32_t thermal_ih_count;
	u_int thermal_alert_pending;
	uint8_t soft_min_logged_mask;
	struct atrium_gpu_power_telemetry last_telemetry;
	bool last_telemetry_valid;
	sbintime_t last_telemetry_at;
	u_int nsample, strikes;
	u_int gfx_holds;		/* GfxOff disallowed for GC regs (5c-2) */
	bool resp_gfxoff_held;		/* GfxOff held by active submit + lease */
	bool submit_active;		/* active/recent submissions within <= 2 s */
	bool energy_cap_limited;	/* binding energy_budget cap active */
	uint32_t submit_depth;		/* aggregate in-flight depth hint */
	sbintime_t last_submit_at;	/* last submission or fence progress */
	uint64_t lease_ids[SI_RESP_LEASES_MAX];
	sbintime_t lease_exp[SI_RESP_LEASES_MAX];
	bool client;			/* the client node is attached (5c-2) */
	u_int reinits;			/* amd_si_reinit runs in the window */
	u_int reinit_total;		/* amd_si_reinit runs since attach */
	sbintime_t reinit_first;	/* when that window began */
};

static uint32_t
si_active_workload_mask(int mode)
{
	switch (mode) {
	case 0:
		return (SMU14_WL_DEFAULT);
	case 1:
		return (SMU14_WL_ACTIVE_3D_COMPUTE);
	case 2:
		return (SMU14_WL_COMPUTE);
	case 3:
		return (SMU14_WL_FULL_SCREEN_3D);
	case 4:
		return (SMU14_WL_ACTIVE_ALL);
	default:
		return (SMU14_WL_DEFAULT);
	}
}

/*
 * Program SMU workload mask under si->lock. Never exceeds firmware V/F or PPT
 * envelopes (A3.2/A3.3); 0xFD disables further workload updates without failing
 * the SMU link.
 */
static void
si_set_workload_locked(struct amd_si *si, uint32_t mask)
{
	uint32_t resp;

	if (si->lost || si->link.failed || si->workload_unsupported ||
	    si->workload_mask == mask)
		return;
	resp = smu_send_ex(&si->link, SMU_SET_WORKLOAD_MASK, mask, NULL, true,
	    true);
	if (resp == SMU_RESP_OK)
		si->workload_mask = mask;
	else if (resp == SMU_RESP_BAD_PREREQ) {
		device_printf(si->sc->dev, "si: SetWorkloadMask(%#x) refused "
		    "(0xfd); staying on firmware default\n", mask);
		si->workload_unsupported = true;
	}
}

static void
si_query_clk_bounds(struct amd_si *si, uint32_t clk, const char *name,
    uint32_t *minp, uint32_t *maxp, uint32_t *cfgp, uint32_t *curp)
{
	uint32_t lo = 0, hi = 0;

	if (si->link.failed)
		return;
	if (smu_send_ex(&si->link, SMU_GET_MIN_DPM_FREQ, clk << 16, &lo,
	    true, true) != SMU_RESP_OK)
		return;
	if (smu_send_ex(&si->link, SMU_GET_MAX_DPM_FREQ, clk << 16, &hi,
	    true, true) != SMU_RESP_OK)
		return;
	if (lo == 0 || hi < lo || hi > SMU14_DPM_CLK_MAX_MHZ) {
		device_printf(si->sc->dev, "si: ignoring implausible %s DPM "
		    "bounds [%u, %u] MHz\n", name, lo, hi);
		return;
	}
	*minp = lo;
	*maxp = hi;
	if (*cfgp == 0)
		*cfgp = hi;
	else if (*cfgp < lo)
		*cfgp = lo;
	else if (*cfgp > hi)
		*cfgp = hi;
	*curp = lo;
	device_printf(si->sc->dev, "si: %s DPM bounds [%u, %u] MHz "
	    "(active floor %u MHz)\n", name, lo, hi, *cfgp);
}

static void
si_query_ppt_bounds_locked(struct amd_si *si)
{
	uint32_t ppt = 0;
	uint32_t resp;

	if (si->link.failed || si->ppt_unsupported)
		return;
	resp = smu_send_ex(&si->link, SMU_GET_PPT_LIMIT, 0, &ppt, true, true);
	if (resp == SMU_RESP_OK) {
		if (ppt >= 15 && ppt <= 1500) {
			si->ppt_default_w = ppt;
			si->cur_ppt_w = ppt;
			si->ppt_min_w = MAX(30u, (ppt * 40u) / 100u);
			if (si->ppt_min_w > ppt)
				si->ppt_min_w = ppt;
			device_printf(si->sc->dev, "si: PPT limit default %u W "
			    "(floor %u W)\n", si->ppt_default_w, si->ppt_min_w);
		} else {
			device_printf(si->sc->dev, "si: ignoring implausible "
			    "PPT limit %u W\n", ppt);
			si->ppt_unsupported = true;
		}
	} else if (resp == SMU_RESP_BAD_PREREQ) {
		device_printf(si->sc->dev, "si: GetPptLimit refused (0xfd); "
		    "power cap control disabled\n");
		si->ppt_unsupported = true;
	}
}

static void
si_query_dpm_bounds_locked(struct amd_si *si)
{
	si_query_clk_bounds(si, SMU14_PPCLK_GFXCLK, "GFXCLK",
	    &si->gfx_min_mhz, &si->gfx_max_mhz, &si->cfg_soft_min_gfx_mhz,
	    &si->cur_soft_min_gfx_mhz);
	si->cur_soft_max_gfx_mhz = si->gfx_max_mhz;
	si_query_clk_bounds(si, SMU14_PPCLK_SOCCLK, "SOCCLK",
	    &si->socclk_min_mhz, &si->socclk_max_mhz,
	    &si->cfg_soft_min_socclk_mhz, &si->cur_soft_min_socclk_mhz);
	si_query_clk_bounds(si, SMU14_PPCLK_UCLK, "UCLK",
	    &si->uclk_min_mhz, &si->uclk_max_mhz, &si->cfg_soft_min_uclk_mhz,
	    &si->cur_soft_min_uclk_mhz);
	si_query_clk_bounds(si, SMU14_PPCLK_FCLK, "FCLK",
	    &si->fclk_min_mhz, &si->fclk_max_mhz, &si->cfg_soft_min_fclk_mhz,
	    &si->cur_soft_min_fclk_mhz);
	si_query_ppt_bounds_locked(si);
}

static uint32_t
si_clamp_soft_min(uint32_t want, uint32_t min_mhz, uint32_t max_mhz)
{
	if (want == 0 || max_mhz == 0 || min_mhz > max_mhz)
		return (min_mhz);
	if (want < min_mhz)
		return (min_mhz);
	if (want > max_mhz)
		return (max_mhz);
	return (want);
}

static void
si_set_soft_max_gfx_locked(struct amd_si *si, uint32_t want_mhz)
{
	uint32_t want, resp;

	if (si->lost || si->link.failed || si->soft_max_unsupported ||
	    si->gfx_min_mhz == 0 || si->gfx_max_mhz == 0 ||
	    si->gfx_min_mhz > si->gfx_max_mhz)
		return;
	want = si_clamp_soft_min(want_mhz, si->gfx_min_mhz, si->gfx_max_mhz);
	if (si->cur_soft_max_gfx_mhz == want)
		return;
	resp = smu_send_ex(&si->link, SMU_SET_SOFT_MAX_BY_FREQ,
	    (SMU14_PPCLK_GFXCLK << 16) | (want & 0xffffu), NULL, true, true);
	if (resp == SMU_RESP_OK) {
		si->cur_soft_max_gfx_mhz = want;
	} else if (resp == SMU_RESP_BAD_PREREQ) {
		device_printf(si->sc->dev, "si: SetSoftMaxByFreq(GFX, %u MHz) "
		    "refused (0xfd); staying on firmware max\n", want);
		si->soft_max_unsupported = true;
	}
}

static void
si_set_ppt_limit_locked(struct amd_si *si, uint32_t want_w, bool force_default)
{
	struct atrium_gpu_power_limits lim;
	sbintime_t now;
	uint64_t since_ms;
	uint32_t want, resp;

	if (si->lost || si->link.failed || si->ppt_unsupported ||
	    si->ppt_default_w == 0)
		return;
	want = want_w;
	if (want < si->ppt_min_w)
		want = si->ppt_min_w;
	if (want > si->ppt_default_w)
		want = si->ppt_default_w;
	if (si->cur_ppt_w == want)
		return;
	lim.cap_min_w = si->ppt_min_w;
	lim.cap_default_w = si->ppt_default_w;
	lim.gfx_max_mhz = si->gfx_max_mhz;
	now = sbinuptime();
	since_ms = si->last_ppt_change_at != 0 ?
	    (uint64_t)((now - si->last_ppt_change_at) / SBT_1MS) : 10000ull;
	if (!force_default &&
	    !atrium_gpu_power_cap_change(si->cur_ppt_w, want, since_ms, &lim))
		return;
	resp = smu_send_ex(&si->link, SMU_SET_PPT_LIMIT, want, NULL, true,
	    true);
	if (resp == SMU_RESP_OK) {
		si->cur_ppt_w = want;
		si->last_ppt_change_at = now;
	} else if (resp == SMU_RESP_BAD_PREREQ) {
		device_printf(si->sc->dev, "si: SetPptLimit(%u W) refused "
		    "(0xfd); power cap control disabled\n", want);
		si->ppt_unsupported = true;
	}
}

static void
si_set_soft_min_locked(struct amd_si *si, bool active);

static void
si_restore_power_defaults_locked(struct amd_si *si)
{
	if (si->lost || si->link.failed)
		return;
	si_set_soft_min_locked(si, false);
	if (si->gfx_max_mhz != 0)
		si_set_soft_max_gfx_locked(si, si->gfx_max_mhz);
	if (si->ppt_default_w != 0)
		si_set_ppt_limit_locked(si, si->ppt_default_w, true);
	si_set_workload_locked(si, SMU14_WL_DEFAULT);
}

static void
si_set_one_soft_min_val(struct amd_si *si, uint32_t clk, uint32_t min_mhz,
    uint32_t max_mhz, uint32_t want_mhz, uint32_t *curp)
{
	uint32_t want, resp;
	uint8_t bit = clk < 8 ? (uint8_t)(1u << clk) : 0;
	bool log_this;

	if (max_mhz == 0 || min_mhz == 0 || min_mhz > max_mhz)
		return;
	want = si_clamp_soft_min(want_mhz, min_mhz, max_mhz);
	if (*curp == want)
		return;
	log_this = want > min_mhz && bit != 0 &&
	    (si->soft_min_logged_mask & bit) == 0;
	resp = smu_send_ex(&si->link, SMU_SET_SOFT_MIN_BY_FREQ,
	    (clk << 16) | (want & 0xffffu), NULL, true, !log_this);
	if (resp == SMU_RESP_OK) {
		*curp = want;
		if (log_this)
			si->soft_min_logged_mask |= bit;
	} else if (resp == SMU_RESP_BAD_PREREQ) {
		device_printf(si->sc->dev, "si: SetSoftMinByFreq(clk=%u, "
		    "%u MHz) refused (0xfd); staying on firmware auto\n",
		    clk, want);
		si->soft_min_unsupported = true;
	}
}

static void
si_set_one_soft_min(struct amd_si *si, uint32_t clk, bool active,
    uint32_t min_mhz, uint32_t max_mhz, uint32_t cfg_mhz, uint32_t *curp)
{
	uint32_t want;

	if (max_mhz == 0 || min_mhz == 0 || min_mhz > max_mhz)
		return;
	want = (active && cfg_mhz > 0) ? cfg_mhz : min_mhz;
	si_set_one_soft_min_val(si, clk, min_mhz, max_mhz, want, curp);
}

/*
 * Raise or restore DPM soft-min strictly inside [min_mhz, max_mhz] under
 * si->lock (A3.2/A3.3/A3.6). Restoring false lowers soft-min back to min_mhz.
 */
static void
si_set_soft_min_locked(struct amd_si *si, bool active)
{
	if (si->lost || si->link.failed || si->soft_min_unsupported)
		return;
	si_set_one_soft_min(si, SMU14_PPCLK_GFXCLK, active, si->gfx_min_mhz,
	    si->gfx_max_mhz, si->cfg_soft_min_gfx_mhz,
	    &si->cur_soft_min_gfx_mhz);
	if (si->link.failed || si->soft_min_unsupported)
		return;
	si_set_one_soft_min(si, SMU14_PPCLK_SOCCLK, active,
	    si->socclk_min_mhz, si->socclk_max_mhz,
	    si->cfg_soft_min_socclk_mhz, &si->cur_soft_min_socclk_mhz);
	if (si->link.failed || si->soft_min_unsupported)
		return;
	si_set_one_soft_min(si, SMU14_PPCLK_UCLK, active, si->uclk_min_mhz,
	    si->uclk_max_mhz, si->cfg_soft_min_uclk_mhz,
	    &si->cur_soft_min_uclk_mhz);
	if (si->link.failed || si->soft_min_unsupported)
		return;
	si_set_one_soft_min(si, SMU14_PPCLK_FCLK, active, si->fclk_min_mhz,
	    si->fclk_max_mhz, si->cfg_soft_min_fclk_mhz,
	    &si->cur_soft_min_fclk_mhz);
}

static void si_set_cgcg_locked(struct amd_si *si, bool allow_cgcg);

static bool
si_sweep_leases_locked(struct amd_si *si, sbintime_t now, sbintime_t *next_exp)
{
	bool any = false;
	sbintime_t earliest = 0;

	for (u_int i = 0; i < SI_RESP_LEASES_MAX; i++) {
		if (si->lease_ids[i] == 0)
			continue;
		if (now >= si->lease_exp[i]) {
			si->lease_ids[i] = 0;
			si->lease_exp[i] = 0;
			continue;
		}
		any = true;
		if (earliest == 0 || si->lease_exp[i] < earliest)
			earliest = si->lease_exp[i];
	}
	if (next_exp != NULL)
		*next_exp = earliest;
	return (any);
}

static void
si_schedule_lease_timer_locked(struct amd_si *si, sbintime_t now,
    sbintime_t earliest)
{
	int tks;

	(void)taskqueue_cancel_timeout(taskqueue_thread, &si->lease_task, NULL);
	if (earliest == 0 || si->stopping)
		return;
	tks = (int)((earliest - now + SBT_1S / hz - 1) / (SBT_1S / hz));
	if (tks < 1)
		tks = 1;
	taskqueue_enqueue_timeout(taskqueue_thread, &si->lease_task, tks);
}

/*
 * Driver-internal demand-adaptive SMU clock/workload reconciliation
 * (game-mode.md §6.4). Driven strictly by active cdevpriv responsiveness
 * leases + queue submission activity (<= 2 s inactivity release), decoupled
 * from open-VM gfx_holds. Thermal/PPT/energy caps unconditionally win.
 */
static void
si_power_apply_adaptive_locked(struct amd_si *si)
{
	struct atrium_gpu_adaptive_input inp;
	struct atrium_gpu_adaptive_output out;
	sbintime_t now = sbinuptime(), next_exp = 0, rem_sbt = 0;
	uint32_t since_ms = SI_SUBMIT_INACTIVITY_MS;
	bool lease_active;

	if (si->stopping || si->lost || si->link.failed)
		return;
	lease_active = si_sweep_leases_locked(si, now, &next_exp);
	if (si->submit_active && si->last_submit_at != 0) {
		sbintime_t diff = now - si->last_submit_at;
		sbintime_t limit = (sbintime_t)SI_SUBMIT_INACTIVITY_MS * SBT_1MS;
		if (diff < limit) {
			since_ms = (uint32_t)(diff / SBT_1MS);
			rem_sbt = limit - diff;
		} else {
			si->submit_active = false;
		}
	}
	memset(&inp, 0, sizeof(inp));
	inp.lease_active = lease_active ? 1u : 0u;
	inp.throttle_mask = si->last_telemetry_valid ?
	    si->last_telemetry.throttle : 0u;
	inp.dpm_min_mhz = si->gfx_min_mhz;
	inp.dpm_max_mhz = si->gfx_max_mhz;
	inp.cfg_soft_min_mhz = si->cfg_soft_min_gfx_mhz;
	inp.since_submit_ms = since_ms;
	inp.in_flight_depth = si->submit_depth;
	inp.energy_cap_limited = si->energy_cap_limited ? 1u : 0u;
	inp.hotspot_c = si->last_telemetry_valid ?
	    si->last_telemetry.hotspot_c : GPU_POWER_UNKNOWN;
	inp.gfx_busy_pct = si->last_telemetry_valid ?
	    si->last_telemetry.gfx_busy_pct : 0xffu;

	if (lease_active) {
		atrium_gpu_power_adaptive_step(&inp, &out);

		if (out.allow_gfxoff == 0) {
			if (!si->resp_gfxoff_held) {
				if (si->gfxoff_pending) {
					(void)taskqueue_cancel_timeout(taskqueue_thread,
					    &si->gfxoff_task, NULL);
					si->gfxoff_pending = false;
				} else if (si->gfx_holds == 0) {
					if (smu_send_ex(&si->link, SMU_DISALLOW_GFXOFF,
					    0, NULL, false, true) != SMU_RESP_OK)
						return;
				}
				si->resp_gfxoff_held = true;
			}
			si_set_cgcg_locked(si, false);
			si_set_workload_locked(si, out.workload_mask);
			if (!si->soft_min_unsupported) {
				si_set_one_soft_min_val(si, SMU14_PPCLK_GFXCLK,
				    si->gfx_min_mhz, si->gfx_max_mhz, out.soft_min_mhz,
				    &si->cur_soft_min_gfx_mhz);
				si_set_one_soft_min(si, SMU14_PPCLK_SOCCLK,
				    out.demanding != 0, si->socclk_min_mhz,
				    si->socclk_max_mhz, si->cfg_soft_min_socclk_mhz,
				    &si->cur_soft_min_socclk_mhz);
				si_set_one_soft_min(si, SMU14_PPCLK_UCLK,
				    out.demanding != 0, si->uclk_min_mhz,
				    si->uclk_max_mhz, si->cfg_soft_min_uclk_mhz,
				    &si->cur_soft_min_uclk_mhz);
				si_set_one_soft_min(si, SMU14_PPCLK_FCLK,
				    out.demanding != 0, si->fclk_min_mhz,
				    si->fclk_max_mhz, si->cfg_soft_min_fclk_mhz,
				    &si->cur_soft_min_fclk_mhz);
			}
		} else {
			si_set_soft_min_locked(si, false);
			si_set_workload_locked(si, out.workload_mask);
			if (si->resp_gfxoff_held) {
				si->resp_gfxoff_held = false;
				if (si->gfx_holds == 0) {
					si_set_cgcg_locked(si, true);
					(void)smu_send_ex(&si->link, SMU_ALLOW_GFXOFF,
					    0, NULL, false, true);
				}
			}
		}
	} else {
		bool hot = si->last_telemetry_valid &&
		    si->last_telemetry.hotspot_c != GPU_POWER_UNKNOWN &&
		    si->last_telemetry.hotspot_c >= SI_HOT_C;
		bool pwr_throttled = si->last_telemetry_valid &&
		    (si->last_telemetry.throttle & 0x6u) != 0; /* POWER | CURRENT */
		bool non_lease_active = si->submit_active &&
		    !si->energy_cap_limited && !hot && !pwr_throttled;

		if (non_lease_active) {
			if (!si->resp_gfxoff_held) {
				if (si->gfxoff_pending) {
					(void)taskqueue_cancel_timeout(taskqueue_thread,
					    &si->gfxoff_task, NULL);
					si->gfxoff_pending = false;
				} else if (si->gfx_holds == 0) {
					if (smu_send_ex(&si->link, SMU_DISALLOW_GFXOFF,
					    0, NULL, false, true) != SMU_RESP_OK)
						return;
				}
				si->resp_gfxoff_held = true;
			}
			si_set_cgcg_locked(si, false);
			si_set_workload_locked(si,
			    si_active_workload_mask(si->active_workload_mode));
			si_set_soft_min_locked(si, true);
		} else {
			int posture = atomic_load_int(&si->fed_posture);
			uint32_t idle_wl = (posture <= 2) ?
			    SMU14_WL_POWER_SAVING : SMU14_WL_DEFAULT;

			si_set_soft_min_locked(si, false);
			si_set_workload_locked(si, idle_wl);
			if (si->resp_gfxoff_held) {
				si->resp_gfxoff_held = false;
				if (si->gfx_holds == 0) {
					si_set_cgcg_locked(si, true);
					(void)smu_send_ex(&si->link, SMU_ALLOW_GFXOFF,
					    0, NULL, false, true);
				}
			}
		}
	}
	si_schedule_lease_timer_locked(si, now, next_exp);
	if (si->submit_active && rem_sbt > 0 && !si->stopping) {
		int rem_tks = (int)((rem_sbt + SBT_1S / hz - 1) /
		    (SBT_1S / hz));
		if (rem_tks < 1)
			rem_tks = 1;
		(void)taskqueue_cancel_timeout(taskqueue_thread,
		    &si->submit_idle_task, NULL);
		taskqueue_enqueue_timeout(taskqueue_thread,
		    &si->submit_idle_task, rem_tks);
	}
}

static void
si_lease_cb(void *arg, int pending __unused)
{
	struct amd_si *si = arg;

	sx_xlock(&si->lock);
	si_power_apply_adaptive_locked(si);
	sx_xunlock(&si->lock);
}

static void
si_submit_idle_cb(void *arg, int pending __unused)
{
	struct amd_si *si = arg;

	sx_xlock(&si->lock);
	si_power_apply_adaptive_locked(si);
	sx_xunlock(&si->lock);
}

static void
si_energy_cb(void *arg, int pending __unused)
{
	struct amd_si *si = arg;
	struct atrium_gpu_power_limits lim;
	struct atrium_gpu_power_levers lev;
	struct atrium_gpu_power_telemetry t;
	uint64_t budget_mw;
	uint32_t grant_w;
	int posture;

	sx_xlock(&si->lock);
	if (si->stopping || si->lost || si->link.failed) {
		sx_xunlock(&si->lock);
		return;
	}
	if (atomic_cmpset_int(&si->thermal_alert_pending, 1, 0)) {
		device_printf(si->sc->dev, "si: thermal/MP1 alert (%u total): "
		    "restoring SMU defaults\n",
		    atomic_load_32(&si->thermal_ih_count));
		si_restore_power_defaults_locked(si);
		if (si->resp_gfxoff_held) {
			si->resp_gfxoff_held = false;
			if (si->gfx_holds == 0) {
				si_set_cgcg_locked(si, true);
				(void)smu_send_ex(&si->link, SMU_ALLOW_GFXOFF,
				    0, NULL, false, true);
			}
		}
		if (smu_metrics(&si->link, si->vram, si->ifver, false, true,
		    &t)) {
			si->last_telemetry = t;
			si->last_telemetry_valid = true;
			si->last_telemetry_at = sbinuptime();
			atomic_store_64(&si->cached_power_mw,
			    t.power_w != GPU_POWER_UNKNOWN ?
			    (uint64_t)t.power_w * 1000ull : 0ull);
		}
		sx_xunlock(&si->lock);
		return;
	}
	budget_mw = atomic_load_64(&si->fed_budget_mw);
	posture = atomic_load_int(&si->fed_posture);
	if (posture < 0)
		posture = 0;
	if (posture > 10)
		posture = 10;
	lim.cap_min_w = si->ppt_min_w;
	lim.cap_default_w = si->ppt_default_w;
	lim.gfx_max_mhz = si->gfx_max_mhz;
	grant_w = budget_mw == 0 ? 0 :
	    (uint32_t)((budget_mw + 999ull) / 1000ull);
	if (atrium_gpu_power_plan((uint32_t)posture, grant_w, &lim,
	    &lev) == 0) {
		si_set_ppt_limit_locked(si, lev.cap_w, false);
		si_set_soft_max_gfx_locked(si, lev.gfx_soft_max_mhz);
	}
	si->energy_cap_limited = (budget_mw > 0 && posture < 9);
	si_power_apply_adaptive_locked(si);
	sx_xunlock(&si->lock);
}

static void
si_set_cgcg_locked(struct amd_si *si, bool allow_cgcg)
{
	bool want_disable;

	if (si->lost || si->link.failed)
		return;
	want_disable = (!allow_cgcg && si->cgcg_active_disable != 0);
	if (si->cgcg_disabled == want_disable)
		return;
	if (amd_gfx12_coarse_clock_gating(si->sc, !want_disable) == 0)
		si->cgcg_disabled = want_disable;
}

static void
si_gfxoff_cb(void *arg, int pending __unused)
{
	struct amd_si *si = arg;

	sx_xlock(&si->lock);
	if (!si->gfxoff_pending || si->gfx_holds > 0 ||
	    si->resp_gfxoff_held || si->stopping || si->lost ||
	    si->link.failed) {
		sx_xunlock(&si->lock);
		return;
	}
	si->gfxoff_pending = false;
	si_set_cgcg_locked(si, true);
	si_set_soft_min_locked(si, false);
	si_set_workload_locked(si, SMU14_WL_DEFAULT);
	(void)smu_send_ex(&si->link, SMU_ALLOW_GFXOFF, 0, NULL, false, true);
	sx_xunlock(&si->lock);
}

/* At most this many re-inits in SI_REINIT_WINDOW s; then the GPU stays lost
 * (a client that wedges the CP on purpose does not get a reset loop). */
#define SI_REINIT_MAX		3
#define SI_REINIT_WINDOW	600

/* Everything down to the GART, GfxOff disallowed meanwhile; then allowed. */
static void
si_down(struct amd_si *si, bool selftest)
{
	struct atrium_amd_softc *sc = si->sc;
	int us;

	(void)smu_send(&si->link, SMU_DISALLOW_GFXOFF, 0, NULL, false);
	for (us = 0; us < GC_WAIT_US && gc_rd(sc, 0, GC12_GB_ADDR_CONFIG) == 0;
	    us += 100)
		DELAY(100);
	if (si->mes != NULL) {
		if (selftest)
			device_printf(sc->dev, "si: dispatch after %u watch "
			    "samples attached: %s\n", si->nsample,
			    amd_mes12_selftest(si->mes) == 0 ? "PASS" :
			    "FAILED");
		if (si->ih != NULL)
			device_printf(sc->dev, "si: %d CP EOP IV(s) since "
			    "attach, %u interrupt(s)\n",
			    amd_ih7_drain_eop(si->ih, 8),
			    amd_ih7_nintr(si->ih));
		amd_mes12_down(si->mes);
		si->mes = NULL;
	}
	amd_ih7_down(si->ih);
	si->ih = NULL;
	if (si->gart_up) {
		amd_gmc12_gart_disable(&si->gt);
		si->gart_up = false;
	}
	si->gfxoff_pending = false;
	si_set_cgcg_locked(si, true);
	si_restore_power_defaults_locked(si);
	(void)smu_send(&si->link, SMU_ALLOW_GFXOFF, 0, NULL, false);
}

/* GET_IRQS on silicon: interrupts taken and whether a vector serves the IH
 * ring (else it is polled). */
void
amd_si_irqs(struct atrium_amd_softc *sc, uint64_t *count, uint32_t *vec)
{
	struct amd_si *si = sc->si;

	*count = 0;
	*vec = 0;
	if (si == NULL)
		return;
	sx_slock(&si->lock);
	if (si->ih != NULL) {
		*count = amd_ih7_nintr(si->ih);
		*vec = amd_ih7_has_vector(si->ih) ? 1 : 0;
	}
	sx_sunlock(&si->lock);
}

static void
si_watch(void *arg, int pending __unused)
{
	struct amd_si *si = arg;
	struct atrium_amd_softc *sc = si->sc;
	struct atrium_gpu_power_telemetry t;
	bool ok, hot = false, busy = false, log, active;

	sx_xlock(&si->lock);
	if (si->stopping || si->lost) {
		sx_xunlock(&si->lock);
		return;
	}
	si->nsample++;
	active = (si->gfx_holds > 0 || si->resp_gfxoff_held ||
	    si->submit_active);
	log = active && (si->nsample % SI_LOG_EVERY == 0);
	ok = smu_metrics(&si->link, si->vram, si->ifver, false, log, &t);
	if (ok) {
		si->last_telemetry = t;
		si->last_telemetry_valid = true;
		si->last_telemetry_at = sbinuptime();
		atomic_store_64(&si->cached_power_mw,
		    t.power_w != GPU_POWER_UNKNOWN ?
		    (uint64_t)t.power_w * 1000ull : 0ull);
		si_power_apply_adaptive_locked(si);
		hot = t.hotspot_c != 0xffff && t.hotspot_c >= SI_HOT_C;
		/* Only check idle-suspicious when no register hold and no recent submit. */
		busy = si->gfx_holds == 0 && !si->resp_gfxoff_held &&
		    !si->submit_active &&
		    atrium_gpu_power_idle_suspicious(&t);
		si->strikes = busy ? si->strikes + 1 : 0;
	}
	if (log || !ok || hot || busy) {
		device_printf(sc->dev, "si: watch #%u: %s%s%s\n", si->nsample,
		    ok ? "telemetry ok" : "no telemetry", hot ? ", HOT" : "",
		    busy ? ", busy with no work queued" : "");
		if (ok && !log)
			device_printf(sc->dev, "smu: telemetry #%u: edge %u C, "
			    "hotspot %u C, power %u W of %u W limit, gfx %u MHz, "
			    "gfx busy %u%%, throttle %#x\n", t.sample,
			    t.edge_c, t.hotspot_c, t.power_w, t.power_limit_w,
			    t.gfx_mhz, t.gfx_busy_pct, t.throttle);
	}
	if (si->link.failed || hot || si->strikes >= SI_BUSY_STRIKES) {
		device_printf(sc->dev, "si: %s; taking the GPU down and "
		    "resetting it (A3.7)\n", si->link.failed ? "SMU link "
		    "failed" : hot ? "hotspot at the limit" : "not idle "
		    "with no work queued");
		/*
		 * With the client node attached its queue and IH consumer
		 * still point at the MES and IH blocks: reset the card
		 * without freeing them (the client refuses all work once
		 * lost; the blocks are leaked at detach).
		 */
		if (!si->link.failed) {
			if (!si->client)
				si_down(si, false);
			else {
				si->gfxoff_pending = false;
				si_set_cgcg_locked(si, true);
				si_restore_power_defaults_locked(si);
			}
		}
		(void)amd_smu_mode1_reset(sc);
		si->lost = true;
		/* Nothing of the card's old state may DMA again. */
		pci_disable_busmaster(sc->dev);
		si->dma_off = true;
	} else {
		int next_secs = (ok && !hot && !busy && si->strikes == 0 &&
		    si->gfx_holds == 0 && !si->resp_gfxoff_held &&
		    !si->submit_active) ? SI_WATCH_IDLE_SECS : SI_WATCH_SECS;
		taskqueue_enqueue_timeout(taskqueue_thread, &si->watch,
		    next_secs * hz);
	}
	sx_xunlock(&si->lock);
}

/*
 * Stages 4a-4e on a card whose SMU is started (smu_start): GART, GFX, IH,
 * MES with the kernel compute queue, the first dispatch, and the idle proof.
 * `attach`: also the attach-time test hooks (5b, 5c-1). On failure all of
 * it is taken down again and *stepp names the step.
 */
static int
si_up(struct amd_si *si, bool attach, const char **stepp)
{
	struct atrium_amd_softc *sc = si->sc;
	const char *step;
	int err, us, vm_test = 0, uq_test = 0;

	/* Stages 4a-4e, GfxOff held off while we set GC up. */
	(void)smu_send(&si->link, SMU_DISALLOW_GFXOFF, 0, NULL, false);
	for (us = 0; us < GC_WAIT_US && gc_rd(sc, 0, GC12_GB_ADDR_CONFIG) == 0;
	    us += 100)
		DELAY(100);
	step = "GART (4a)";
	if ((err = amd_gmc12_gart_enable(sc, si->vram, &si->gt)) != 0)
		goto down;
	si->gart_up = true;
	step = "GFX setup (4c)";
	if ((err = amd_gfx12_setup(sc)) != 0)
		goto down;
	step = "IH (4b)";
	if ((err = amd_ih7_up(sc, &si->gt, &si->ih)) != 0)
		goto down;
	step = "MES (4d)";
	if ((err = amd_mes12_up(sc, &si->gt, true, &si->mes)) != 0)
		goto down;
	step = "dispatch (4e)";
	err = amd_mes12_selftest(si->mes);
	device_printf(sc->dev, "si: dispatch at attach: %s; %d CP EOP IV(s)\n",
	    err == 0 ? "PASS" : "FAILED", amd_ih7_drain_eop(si->ih, 8));
	if (err != 0)
		goto down;
	if (attach)
		TUNABLE_INT_FETCH("hw.atrium_gpu.vm_test", &vm_test);
	if (vm_test) {
		step = "per-client page table (5b)";
		err = amd_mes12_vmtest(si->mes);
		device_printf(sc->dev, "si: VM test at attach: %s; %d CP EOP "
		    "IV(s)\n", err == 0 ? "PASS" : "FAILED",
		    amd_ih7_drain_eop(si->ih, 8));
		if (err != 0)
			goto down;
	}
	if (attach)
		TUNABLE_INT_FETCH("hw.atrium_gpu.uq_test", &uq_test);
	if (uq_test) {
		step = "MES user queues (5c-1)";
		err = amd_mes12_uqtest(si->mes);
		device_printf(sc->dev, "si: user-queue test at attach: %s; %d "
		    "CP EOP IV(s)\n", err == 0 ? "PASS" : "FAILED",
		    amd_ih7_drain_eop(si->ih, 8));
		if (err != 0)
			goto down;
	}
	if (!si->link.failed)
		si_query_dpm_bounds_locked(si);
	(void)smu_send(&si->link, SMU_ALLOW_GFXOFF, 0, NULL, false);
	step = "idle proof while attached";
	if (!smu_sample(&si->link, si->vram, si->ifver, 5,
	    "attached, MES up, no work")) {
		device_printf(sc->dev, "si: could not prove the card idle "
		    "while attached (A3.9)\n");
		err = EIO;
		goto down;
	}
	step = "SMU link";
	if (si->link.failed) {
		err = EIO;
		goto down;
	}
	return (0);
down:
	*stepp = step;
	si_down(si, false);
	return (err);
}

/*
 * dev.atrium_gpu_amd_pci.N.si_protected_regs (root only, skipped by sysctl
 * -a): the registers the hostile-PM4 test (si-client-test 14) aims client
 * packets at, one per line as "name dword-address value mode", from this
 * card's per-IP tables, then "reinits N". Mode "w": the test writes back the
 * value read here, so a write that lands changes nothing. Only targets the
 * kernel alone sets, once per bring-up, are "w": context 0 (the GART) on
 * both hubs, the IH ring, MES's pipe control. Not contexts 8-15: MES may
 * point one at a new VM between this read and the test's write. Mode "r":
 * read only, because a write could race a live SMU message's argument. GC
 * values are read with GfxOff held off.
 */
static int
si_protected_regs_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	struct amd_si *si;
	struct sbuf *sb;
	struct {
		const char	*name;
		bus_size_t	 off;
		bool		 w;
	} t[5];
	u_int i;
	int err, held;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if ((si = sc->si) == NULL)
		return (ENXIO);
	t[0].name = "gc_vm_ctx0_pt_base_lo";
	t[0].off = amd_gmc12_ctx_base_reg(sc, true, 0);
	t[0].w = true;
	t[1].name = "mm_vm_ctx0_pt_base_lo";
	t[1].off = amd_gmc12_ctx_base_reg(sc, false, 0);
	t[1].w = true;
	t[2].name = "ih_rb_base";
	t[2].off = amd_ih7_rb_base_reg(sc);
	t[2].w = true;
	t[3].name = "cp_mes_cntl";
	t[3].off = amd_mes12_cntl_reg(sc);
	t[3].w = true;
	t[4].name = "smu_msg_arg";
	t[4].off = si->link.gen != NULL ?
	    smu_reg(sc, si->link.gen->reg_arg) : 0;
	t[4].w = false;

	held = amd_si_gfx_hold(sc) == 0;
	sb = sbuf_new_for_sysctl(NULL, NULL, 512, req);
	sx_xlock(&si->lock);
	for (i = 0; held && !si->lost && i < nitems(t); i++) {
		if (t[i].off == 0 || t[i].off + 4 > rman_get_size(sc->regs))
			continue;
		sbuf_printf(sb, "%s %#jx %#x %s\n", t[i].name,
		    (uintmax_t)(t[i].off / 4), amd_mmio_read32(sc, t[i].off),
		    t[i].w ? "w" : "r");
	}
	sbuf_printf(sb, "reinits %u%s\n", si->reinit_total,
	    si->lost || !held ? " lost" : "");
	sx_xunlock(&si->lock);
	err = sbuf_finish(sb);
	sbuf_delete(sb);
	if (held)
		amd_si_gfx_release(sc);
	return (err);
}

enum si_power_field {
	SI_PWR_GFX_MHZ = 0,
	SI_PWR_GFX_TARGET_MHZ,
	SI_PWR_GFX_PREDS_MHZ,
	SI_PWR_MEM_MHZ,
	SI_PWR_POWER_W,
	SI_PWR_BOARD_POWER_W,
	SI_PWR_POWER_LIMIT_W,
	SI_PWR_EDGE_C,
	SI_PWR_HOTSPOT_C,
	SI_PWR_MEM_C,
	SI_PWR_VR_C,
	SI_PWR_FAN_RPM,
	SI_PWR_FAN_PCT,
	SI_PWR_GFX_BUSY_PCT,
	SI_PWR_THROTTLE,
	SI_PWR_WORKLOAD_MASK,
	SI_PWR_GFX_HOLDS,
	SI_PWR_GFX_MIN_MHZ,
	SI_PWR_GFX_MAX_MHZ,
	SI_PWR_SOCCLK_MIN_MHZ,
	SI_PWR_SOCCLK_MAX_MHZ,
	SI_PWR_UCLK_MIN_MHZ,
	SI_PWR_UCLK_MAX_MHZ,
	SI_PWR_FCLK_MIN_MHZ,
	SI_PWR_FCLK_MAX_MHZ,
	SI_PWR_ACTIVE_SOFT_MIN_GFX_MHZ,
	SI_PWR_ACTIVE_SOFT_MIN_SOCCLK_MHZ,
	SI_PWR_ACTIVE_SOFT_MIN_UCLK_MHZ,
	SI_PWR_ACTIVE_SOFT_MIN_FCLK_MHZ,
	SI_PWR_CGCG_DISABLED,
	SI_PWR_PPT_DEFAULT_W,
	SI_PWR_PPT_CUR_W,
	SI_PWR_SOFT_MAX_GFX_MHZ,
	SI_PWR_FED_POSTURE,
	SI_PWR_THERMAL_IH_COUNT,
};

static int
si_power_telemetry_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	enum si_power_field field = (enum si_power_field)arg2;
	struct amd_si *si;
	struct atrium_gpu_power_telemetry t;
	sbintime_t now;
	uint32_t val = 0;
	bool valid, direct_state = true;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	switch (field) {
	case SI_PWR_WORKLOAD_MASK:
		val = si->workload_mask;
		break;
	case SI_PWR_GFX_HOLDS:
		val = si->gfx_holds;
		break;
	case SI_PWR_GFX_MIN_MHZ:
		val = si->gfx_min_mhz;
		break;
	case SI_PWR_GFX_MAX_MHZ:
		val = si->gfx_max_mhz;
		break;
	case SI_PWR_SOCCLK_MIN_MHZ:
		val = si->socclk_min_mhz;
		break;
	case SI_PWR_SOCCLK_MAX_MHZ:
		val = si->socclk_max_mhz;
		break;
	case SI_PWR_UCLK_MIN_MHZ:
		val = si->uclk_min_mhz;
		break;
	case SI_PWR_UCLK_MAX_MHZ:
		val = si->uclk_max_mhz;
		break;
	case SI_PWR_FCLK_MIN_MHZ:
		val = si->fclk_min_mhz;
		break;
	case SI_PWR_FCLK_MAX_MHZ:
		val = si->fclk_max_mhz;
		break;
	case SI_PWR_ACTIVE_SOFT_MIN_GFX_MHZ:
		val = si->cur_soft_min_gfx_mhz;
		break;
	case SI_PWR_ACTIVE_SOFT_MIN_SOCCLK_MHZ:
		val = si->cur_soft_min_socclk_mhz;
		break;
	case SI_PWR_ACTIVE_SOFT_MIN_UCLK_MHZ:
		val = si->cur_soft_min_uclk_mhz;
		break;
	case SI_PWR_ACTIVE_SOFT_MIN_FCLK_MHZ:
		val = si->cur_soft_min_fclk_mhz;
		break;
	case SI_PWR_CGCG_DISABLED:
		val = si->cgcg_disabled ? 1 : 0;
		break;
	case SI_PWR_PPT_DEFAULT_W:
		val = si->ppt_default_w;
		break;
	case SI_PWR_PPT_CUR_W:
		val = si->cur_ppt_w;
		break;
	case SI_PWR_SOFT_MAX_GFX_MHZ:
		val = si->cur_soft_max_gfx_mhz;
		break;
	case SI_PWR_FED_POSTURE:
		val = (uint32_t)atomic_load_int(&si->fed_posture);
		break;
	case SI_PWR_THERMAL_IH_COUNT:
		val = atomic_load_32(&si->thermal_ih_count);
		break;
	default:
		direct_state = false;
		break;
	}
	if (direct_state) {
		sx_xunlock(&si->lock);
		return (sysctl_handle_32(oidp, &val, 0, req));
	}
	now = sbinuptime();
	if ((!si->last_telemetry_valid ||
	    now - si->last_telemetry_at >= SI_TELEMETRY_STALE_MS * SBT_1MS) &&
	    !si->lost && !si->link.failed) {
		if (smu_metrics(&si->link, si->vram, si->ifver, false, false,
		    &t)) {
			si->last_telemetry = t;
			si->last_telemetry_valid = true;
			si->last_telemetry_at = now;
			atomic_store_64(&si->cached_power_mw,
			    t.power_w != GPU_POWER_UNKNOWN ?
			    (uint64_t)t.power_w * 1000ull : 0ull);
		}
	}
	valid = si->last_telemetry_valid;
	t = si->last_telemetry;
	sx_xunlock(&si->lock);
	if (!valid)
		return (EIO);
	switch (field) {
	case SI_PWR_GFX_MHZ:
		val = t.gfx_mhz;
		break;
	case SI_PWR_GFX_TARGET_MHZ:
		val = t.gfx_target_mhz;
		break;
	case SI_PWR_GFX_PREDS_MHZ:
		val = t.gfx_preds_mhz;
		break;
	case SI_PWR_MEM_MHZ:
		val = t.mem_mhz;
		break;
	case SI_PWR_POWER_W:
		val = t.power_w;
		break;
	case SI_PWR_BOARD_POWER_W:
		val = t.board_power_w;
		break;
	case SI_PWR_POWER_LIMIT_W:
		val = t.power_limit_w;
		break;
	case SI_PWR_EDGE_C:
		val = t.edge_c;
		break;
	case SI_PWR_HOTSPOT_C:
		val = t.hotspot_c;
		break;
	case SI_PWR_MEM_C:
		val = t.mem_c;
		break;
	case SI_PWR_VR_C:
		val = t.vr_c;
		break;
	case SI_PWR_FAN_RPM:
		val = t.fan_rpm;
		break;
	case SI_PWR_FAN_PCT:
		val = t.fan_pct;
		break;
	case SI_PWR_GFX_BUSY_PCT:
		val = t.gfx_busy_pct;
		break;
	case SI_PWR_THROTTLE:
		val = t.throttle;
		break;
	default:
		return (EINVAL);
	}
	return (sysctl_handle_32(oidp, &val, 0, req));
}

static int
si_power_gfxoff_delay_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	struct amd_si *si;
	int val, err;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	val = si->gfxoff_delay_ms;
	sx_xunlock(&si->lock);

	err = sysctl_handle_int(oidp, &val, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (val < 0 || val > SI_GFXOFF_DELAY_MAX_MS)
		return (EINVAL);

	sx_xlock(&si->lock);
	if (sc->si != si || si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	si->gfxoff_delay_ms = val;
	if (val == 0 && si->gfxoff_pending && si->gfx_holds == 0 &&
	    !si->lost && !si->link.failed) {
		(void)taskqueue_cancel_timeout(taskqueue_thread,
		    &si->gfxoff_task, NULL);
		si->gfxoff_pending = false;
		si_set_cgcg_locked(si, true);
		si_set_soft_min_locked(si, false);
		si_set_workload_locked(si, SMU14_WL_DEFAULT);
		(void)smu_send_ex(&si->link, SMU_ALLOW_GFXOFF, 0, NULL, false,
		    true);
	}
	sx_xunlock(&si->lock);
	return (0);
}

static int
si_power_cgcg_active_disable_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	struct amd_si *si;
	int val, err;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	val = si->cgcg_active_disable;
	sx_xunlock(&si->lock);

	err = sysctl_handle_int(oidp, &val, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (val < 0 || val > 1)
		return (EINVAL);

	sx_xlock(&si->lock);
	if (sc->si != si || si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	si->cgcg_active_disable = val;
	if (si->gfx_holds > 0 || si->gfxoff_pending)
		si_set_cgcg_locked(si, val == 0);
	sx_xunlock(&si->lock);
	return (0);
}

static int
si_power_syncobj_spin_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	struct amd_si *si;
	int val, err;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	val = atomic_load_int(&sc->syncobj_spin_us);
	err = sysctl_handle_int(oidp, &val, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (val < 0 || val > 500)
		return (EINVAL);
	atomic_store_int(&sc->syncobj_spin_us, val);
	return (0);
}

static int
si_power_workload_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	struct amd_si *si;
	int val, err;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	val = si->active_workload_mode;
	sx_xunlock(&si->lock);

	err = sysctl_handle_int(oidp, &val, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (val < 0 || val > SI_WORKLOAD_MODE_MAX)
		return (EINVAL);

	sx_xlock(&si->lock);
	if (sc->si != si || si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	si->active_workload_mode = val;
	if (si->gfx_holds > 0 || si->gfxoff_pending)
		si_set_workload_locked(si, si_active_workload_mask(val));
	sx_xunlock(&si->lock);
	return (0);
}

static int
si_power_soft_min_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	u_int clk = (u_int)arg2;
	struct amd_si *si;
	int val, max_mhz, err;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	switch (clk) {
	case SMU14_PPCLK_GFXCLK:
		val = (int)si->cfg_soft_min_gfx_mhz;
		max_mhz = (int)si->gfx_max_mhz;
		break;
	case SMU14_PPCLK_SOCCLK:
		val = (int)si->cfg_soft_min_socclk_mhz;
		max_mhz = (int)si->socclk_max_mhz;
		break;
	case SMU14_PPCLK_UCLK:
		val = (int)si->cfg_soft_min_uclk_mhz;
		max_mhz = (int)si->uclk_max_mhz;
		break;
	case SMU14_PPCLK_FCLK:
		val = (int)si->cfg_soft_min_fclk_mhz;
		max_mhz = (int)si->fclk_max_mhz;
		break;
	default:
		sx_xunlock(&si->lock);
		return (EINVAL);
	}
	sx_xunlock(&si->lock);

	err = sysctl_handle_int(oidp, &val, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (val < 0 || (max_mhz > 0 && val > max_mhz) ||
	    (max_mhz == 0 && val > (int)SMU14_DPM_CLK_MAX_MHZ))
		return (EINVAL);

	sx_xlock(&si->lock);
	if (sc->si != si || si->stopping) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	switch (clk) {
	case SMU14_PPCLK_GFXCLK:
		si->cfg_soft_min_gfx_mhz = (uint32_t)val;
		break;
	case SMU14_PPCLK_SOCCLK:
		si->cfg_soft_min_socclk_mhz = (uint32_t)val;
		break;
	case SMU14_PPCLK_UCLK:
		si->cfg_soft_min_uclk_mhz = (uint32_t)val;
		break;
	case SMU14_PPCLK_FCLK:
		si->cfg_soft_min_fclk_mhz = (uint32_t)val;
		break;
	}
	if (clk < 8)
		si->soft_min_logged_mask &= (uint8_t)~(1u << clk);
	if (si->gfx_holds > 0 || si->gfxoff_pending)
		si_set_soft_min_locked(si, true);
	sx_xunlock(&si->lock);
	return (0);
}

static int
si_power_fed_budget_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;
	struct amd_si *si;
	uint64_t val;

	if ((si = sc->si) == NULL)
		return (ENXIO);
	val = atomic_load_64(&si->fed_budget_mw);
	return (sysctl_handle_64(oidp, &val, 0, req));
}

static void
si_power_sysctls_init(struct atrium_amd_softc *sc)
{
	static const struct {
		const char		*name;
		enum si_power_field	 field;
		const char		*descr;
	} ro[] = {
		{ "gfx_mhz", SI_PWR_GFX_MHZ, "GFX clock post-DS (MHz)" },
		{ "gfx_target_mhz", SI_PWR_GFX_TARGET_MHZ, "GFX clock target (MHz)" },
		{ "gfx_preds_mhz", SI_PWR_GFX_PREDS_MHZ, "GFX clock pre-DS (MHz)" },
		{ "mem_mhz", SI_PWR_MEM_MHZ, "Memory clock (MHz)" },
		{ "power_w", SI_PWR_POWER_W, "Package power (W)" },
		{ "board_power_w", SI_PWR_BOARD_POWER_W, "Board power (W)" },
		{ "power_limit_w", SI_PWR_POWER_LIMIT_W, "Enforced power limit (W)" },
		{ "edge_c", SI_PWR_EDGE_C, "Edge temperature (C)" },
		{ "hotspot_c", SI_PWR_HOTSPOT_C, "Hotspot temperature (C)" },
		{ "mem_c", SI_PWR_MEM_C, "Memory temperature (C)" },
		{ "vr_c", SI_PWR_VR_C, "VR temperature (C)" },
		{ "fan_rpm", SI_PWR_FAN_RPM, "Fan speed (RPM)" },
		{ "fan_pct", SI_PWR_FAN_PCT, "Fan PWM (%)" },
		{ "gfx_busy_pct", SI_PWR_GFX_BUSY_PCT, "GFX busy (%)" },
		{ "throttle", SI_PWR_THROTTLE, "Active throttle class bitmask" },
		{ "workload_mask", SI_PWR_WORKLOAD_MASK, "Active SMU SetWorkloadMask bitmask" },
		{ "gfx_holds", SI_PWR_GFX_HOLDS, "Active GfxOff hold reference count" },
		{ "gfx_min_mhz", SI_PWR_GFX_MIN_MHZ, "Firmware minimum GFXCLK DPM (MHz)" },
		{ "gfx_max_mhz", SI_PWR_GFX_MAX_MHZ, "Firmware maximum GFXCLK DPM (MHz)" },
		{ "socclk_min_mhz", SI_PWR_SOCCLK_MIN_MHZ, "Firmware minimum SOCCLK DPM (MHz)" },
		{ "socclk_max_mhz", SI_PWR_SOCCLK_MAX_MHZ, "Firmware maximum SOCCLK DPM (MHz)" },
		{ "uclk_min_mhz", SI_PWR_UCLK_MIN_MHZ, "Firmware minimum UCLK DPM (MHz)" },
		{ "uclk_max_mhz", SI_PWR_UCLK_MAX_MHZ, "Firmware maximum UCLK DPM (MHz)" },
		{ "fclk_min_mhz", SI_PWR_FCLK_MIN_MHZ, "Firmware minimum FCLK DPM (MHz)" },
		{ "fclk_max_mhz", SI_PWR_FCLK_MAX_MHZ, "Firmware maximum FCLK DPM (MHz)" },
		{ "active_soft_min_gfx_mhz", SI_PWR_ACTIVE_SOFT_MIN_GFX_MHZ, "Programmed GFXCLK soft-min (MHz)" },
		{ "active_soft_min_socclk_mhz", SI_PWR_ACTIVE_SOFT_MIN_SOCCLK_MHZ, "Programmed SOCCLK soft-min (MHz)" },
		{ "active_soft_min_uclk_mhz", SI_PWR_ACTIVE_SOFT_MIN_UCLK_MHZ, "Programmed UCLK soft-min (MHz)" },
		{ "active_soft_min_fclk_mhz", SI_PWR_ACTIVE_SOFT_MIN_FCLK_MHZ, "Programmed FCLK soft-min (MHz)" },
		{ "cgcg_disabled", SI_PWR_CGCG_DISABLED, "Coarse-grain clock gating disabled while held (0/1)" },
		{ "ppt_default_w", SI_PWR_PPT_DEFAULT_W, "Firmware default PPT limit (W)" },
		{ "ppt_cur_w", SI_PWR_PPT_CUR_W, "Programmed PPT limit (W)" },
		{ "soft_max_gfx_mhz", SI_PWR_SOFT_MAX_GFX_MHZ, "Programmed GFXCLK soft-max ceiling (MHz)" },
		{ "fed_posture", SI_PWR_FED_POSTURE, "Laminar energy federation posture (0..10)" },
		{ "thermal_ih_count", SI_PWR_THERMAL_IH_COUNT, "Thermal/MP1 interrupt alerts received" },
	};
	struct sysctl_ctx_list *ctx = device_get_sysctl_ctx(sc->dev);
	struct sysctl_oid *pwr;
	size_t i;

	pwr = SYSCTL_ADD_NODE(ctx,
	    SYSCTL_CHILDREN(device_get_sysctl_tree(sc->dev)), OID_AUTO,
	    "power", CTLFLAG_RD | CTLFLAG_MPSAFE, 0,
	    "SMU power telemetry and bounded policy");
	if (pwr == NULL)
		return;
	for (i = 0; i < nitems(ro); i++)
		SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
		    ro[i].name, CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
		    sc, (intptr_t)ro[i].field, si_power_telemetry_sysctl,
		    "IU", ro[i].descr);
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "gfxoff_delay_ms", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc,
	    0, si_power_gfxoff_delay_sysctl, "I",
	    "Bounded AllowGfxOff release hysteresis in ms (0..1000)");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "active_workload", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc,
	    0, si_power_workload_sysctl, "I",
	    "Active workload profile (0=default, 1=3D|compute, 2=compute, 3=3D, 4=all)");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "soft_min_gfx_mhz", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc,
	    SMU14_PPCLK_GFXCLK, si_power_soft_min_sysctl, "I",
	    "Active GFXCLK soft-min MHz while held (0=auto, clamped to [gfx_min, gfx_max])");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "soft_min_socclk_mhz", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc,
	    SMU14_PPCLK_SOCCLK, si_power_soft_min_sysctl, "I",
	    "Active SOCCLK soft-min MHz while held (0=auto, clamped to [socclk_min, socclk_max])");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "soft_min_uclk_mhz", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc,
	    SMU14_PPCLK_UCLK, si_power_soft_min_sysctl, "I",
	    "Active UCLK soft-min MHz while held (0=auto, clamped to [uclk_min, uclk_max])");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "soft_min_fclk_mhz", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc,
	    SMU14_PPCLK_FCLK, si_power_soft_min_sysctl, "I",
	    "Active FCLK soft-min MHz while held (0=auto, clamped to [fclk_min, fclk_max])");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "cgcg_active_disable", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE,
	    sc, 0, si_power_cgcg_active_disable_sysctl, "I",
	    "Disable GC CGCG/CGLS while held (0=keep enabled, 1=disable while held)");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "syncobj_spin_us", CTLTYPE_INT | CTLFLAG_RW | CTLFLAG_MPSAFE,
	    sc, 0, si_power_syncobj_spin_sysctl, "I",
	    "Bounded adaptive hardware-fence spin window in us (0..500)");
	SYSCTL_ADD_PROC(ctx, SYSCTL_CHILDREN(pwr), OID_AUTO,
	    "fed_budget_mw", CTLTYPE_U64 | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    sc, 0, si_power_fed_budget_sysctl, "QU",
	    "Last granted Laminar energy federation budget (mW, 0=uncapped)");
}

int
amd_si_attach(struct atrium_amd_softc *sc)
{
	struct amd_si *si;
	const char *step = "SMU link";
	int err;

	si = malloc(sizeof(*si), M_DEVBUF, M_WAITOK | M_ZERO);
	si->sc = sc;
	si->gfxoff_delay_ms = SI_GFXOFF_DELAY_DEFAULT_MS;
	si->active_workload_mode = 2;
	si->cgcg_active_disable = 0;
	si->workload_mask = SMU14_WL_DEFAULT;
	si->fed_posture = 5;
	si->reinit_max = SI_REINIT_MAX;
	si->reinit_window_s = SI_REINIT_WINDOW;
	atomic_store_int(&sc->syncobj_spin_us, 250);
	sx_init(&si->lock, "atrium-gpu-si");
	TIMEOUT_TASK_INIT(taskqueue_thread, &si->watch, 0, si_watch, si);
	TIMEOUT_TASK_INIT(taskqueue_thread, &si->gfxoff_task, 0, si_gfxoff_cb,
	    si);
	TIMEOUT_TASK_INIT(taskqueue_thread, &si->lease_task, 0, si_lease_cb,
	    si);
	TIMEOUT_TASK_INIT(taskqueue_thread, &si->submit_idle_task, 0,
	    si_submit_idle_cb, si);
	TASK_INIT(&si->energy_task, 0, si_energy_cb, si);

	err = smu_open(sc, &si->link, &si->vram, &si->vram_rid,
	    &si->table_mc);
	if (err != 0)
		goto fail;
	step = "SMU start and idle proof";
	err = smu_start(&si->link, si->vram, si->table_mc, &si->ifver);
	if (err != 0)
		goto fail;

	if ((err = si_up(si, true, &step)) != 0)
		goto fail;
	sc->si = si;
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(sc->dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(sc->dev)), OID_AUTO,
	    "si_protected_regs", CTLTYPE_STRING | CTLFLAG_RD | CTLFLAG_SKIP |
	    CTLFLAG_MPSAFE, sc, 0, si_protected_regs_sysctl, "A",
	    "registers the hostile-PM4 test aims at (root only)");
	si_power_sysctls_init(sc);
	taskqueue_enqueue_timeout(taskqueue_thread, &si->watch,
	    SI_WATCH_SECS * hz);
	device_printf(sc->dev, "si: stage 5a: attached and idle (MES up, "
	    "kernel compute queue ready); watching telemetry every %d s\n",
	    SI_WATCH_SECS);
	return (0);

fail:
	device_printf(sc->dev, "si: stage 5a: attach failed at %s (%d)\n",
	    step, err);
	if (si->vram != NULL)
		bus_release_resource(sc->dev, SYS_RES_MEMORY, si->vram_rid,
		    si->vram);
	sx_destroy(&si->lock);
	free(si, M_DEVBUF);
	return (err);
}

/*
 * Stage 5c-2: what the client node (si_client.c, in the gpu module) uses.
 * GC registers read 0 and drop writes while GfxOff is in effect, so the
 * client node holds GfxOff off while it has VMs (whose GFXHUB contexts,
 * fault status and wave kills are GC registers) and around its own
 * register work; the last release allows GfxOff again.
 */
struct amd_gart *
amd_si_gart(struct atrium_amd_softc *sc)
{
	return (sc->si != NULL ? &sc->si->gt : NULL);
}

/*
 * 5d: the VRAM allocator's range. Below AMD_SI_VRAM_DRIVER_END is the
 * driver's own fixed area (PSP staging at 64 MiB, IP firmware at 68, the
 * SMU table at 84, the GART table at 88, the page-table pool at 92). From
 * the lowest PSP reservation up is the PSP's, and the top of VRAM also
 * holds what the VBIOS and memory training keep (amdgpu reserves those
 * near the top too), so the range ends at the lowest reservation; with
 * none reported, 1 GiB below the top. Silicon need not wipe VRAM at a
 * reset, so the whole range is scrubbed before it is first handed out.
 */
int
amd_si_vram_init(struct atrium_amd_softc *sc)
{
	struct amd_gart *gt = amd_si_gart(sc);
	uint64_t device, lo = AMD_SI_VRAM_DRIVER_END, hi, bar;
	bool reported = false;
	u_int i;
	int err;

	if (gt == NULL || gt->fb_end <= gt->fb_start)
		return (ENXIO);
	device = gt->fb_end - gt->fb_start + 1;
	hi = device;
	for (i = 0; i < nitems(sc->psp_resv_off); i++) {
		if (sc->psp_resv_size[i] == 0)
			continue;
		reported = true;
		hi = MIN(hi, sc->psp_resv_off[i]);
	}
	if (!reported)
		hi = device > (1ull << 30) ? device - (1ull << 30) : 0;
	hi &= ~((2ull << 20) - 1);
	if (hi <= lo + (64ull << 20)) {
		device_printf(sc->dev, "VRAM: no room for the allocator "
		    "(device %ju MiB, end %#jx)\n", (uintmax_t)(device >> 20),
		    (uintmax_t)hi);
		return (ENOSPC);
	}
	if (!reported)
		device_printf(sc->dev, "VRAM: the PSP reported no "
		    "reservation; keeping the top 1 GiB out\n");
	if ((err = amd_vram_init_range(sc, device, lo, hi, true)) != 0)
		return (err);
	/*
	 * The part of the range inside BAR0 is CPU-visible: client page
	 * tables live there (gmc12.c AMD_VM12_4L_HEAP, written through
	 * BAR0); ordinary allocations go above it first.
	 */
	bar = gt->vram != NULL ? rman_get_size(gt->vram) : 0;
	if (gt->vram != NULL)
		sc->vram.bar_pa = rman_get_start(gt->vram);
	if (bar > lo)
		sc->vram.visible = MIN(bar, hi);
	return (0);
}

struct mes *
amd_si_mes(struct atrium_amd_softc *sc)
{
	return (sc->si != NULL ? sc->si->mes : NULL);
}

struct amd_ih7 *
amd_si_ih(struct atrium_amd_softc *sc)
{
	return (sc->si != NULL ? sc->si->ih : NULL);
}

/* Up, and not taken down by the watch (A3.7) or a failed SMU link. */
void
amd_si_client_attached(struct atrium_amd_softc *sc, bool on)
{
	struct amd_si *si = sc->si;

	if (si == NULL)
		return;
	sx_xlock(&si->lock);
	si->client = on;
	sx_xunlock(&si->lock);
}

/*
 * The last rung (5c-2b): the client side found the card in a state it
 * cannot undo (a user queue MES will not remove). Reset the card (mode 1),
 * mark it lost, and turn bus mastering off, so nothing the old state
 * pointed at can be read or written by the GPU again: everything the
 * driver kept for it may then be freed. Idempotent. Every client queue is
 * lost; detach proceeds normally.
 */
void
amd_si_lose(struct atrium_amd_softc *sc, const char *why)
{
	struct amd_si *si = sc->si;

	if (si == NULL)
		return;
	sx_xlock(&si->lock);
	if (!si->lost) {
		device_printf(sc->dev, "si: %s; resetting the GPU, every "
		    "client queue is lost\n", why);
		if (!si->link.failed)
			(void)amd_smu_mode1_reset(sc);
		si->lost = true;
	}
	if (!si->dma_off) {
		pci_disable_busmaster(sc->dev);
		si->dma_off = true;
	}
	sx_xunlock(&si->lock);
}

/*
 * A CP-side fault left a user queue whose HQD will not stop (box runs
 * a0597b2d..fdadff06; Shankar 2026-11-13: reset and re-init the whole GPU,
 * as amdgpu does). The client side (si_client.c si_recover) has failed every
 * queue's work and let go of its kernel queue and the IH consumer. Here: the
 * mode 1 reset (amd_si_lose, if not done yet), the old generation's memory
 * freed without the hardware, bus mastering back on, the PSP firmware load
 * and stages 3-4e again (si_up), as at attach. Old VMs and queues stay lost
 * until their fds close; new ones run on the new generation. 0: usable
 * again. Else the GPU stays lost (reset, bus mastering off) as before.
 */
int
amd_si_reinit(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;
	const char *step = "PSP firmware load";
	sbintime_t now = sbinuptime();
	int err, us;

	if (si == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->stopping || si->link.failed) {
		sx_xunlock(&si->lock);
		return (EIO);
	}
	(void)taskqueue_cancel_timeout(taskqueue_thread, &si->gfxoff_task,
	    NULL);
	si->gfxoff_pending = false;
	si->cgcg_disabled = false;
	si->workload_mask = SMU14_WL_DEFAULT;
	si->workload_unsupported = false;
	si->cur_soft_min_gfx_mhz = 0;
	si->cur_soft_min_socclk_mhz = 0;
	si->cur_soft_min_uclk_mhz = 0;
	si->cur_soft_min_fclk_mhz = 0;
	si->soft_min_logged_mask = 0;
	si->soft_min_unsupported = false;
	si->cur_soft_max_gfx_mhz = 0;
	si->soft_max_unsupported = false;
	si->cur_ppt_w = 0;
	si->ppt_default_w = 0;
	si->ppt_min_w = 0;
	si->ppt_unsupported = false;
	si->last_ppt_change_at = 0;
	u_int max_r = si->reinit_max != 0 ? si->reinit_max : SI_REINIT_MAX;
	u_int win_s = si->reinit_window_s != 0 ?
	    si->reinit_window_s : SI_REINIT_WINDOW;
	if (si->reinits == 0 ||
	    now - si->reinit_first > (sbintime_t)win_s * SBT_1S) {
		si->reinits = 0;
		si->reinit_first = now;
	}
	if (si->reinits >= max_r) {
		device_printf(sc->dev, "si: %u GPU re-inits in %u s; the GPU "
		    "stays lost until the driver is reloaded\n", si->reinits,
		    win_s);
		sx_xunlock(&si->lock);
		return (EIO);
	}
	si->reinits++;
	si->reinit_total++;
	if (!si->lost) {
		device_printf(sc->dev, "si: resetting the GPU for a re-init\n");
		(void)amd_smu_mode1_reset(sc);
		si->lost = true;
	}
	if (!si->dma_off) {
		pci_disable_busmaster(sc->dev);
		si->dma_off = true;
	}
	/* The old generation: nothing of it can be reached any more. */
	amd_mes12_free_lost(si->mes);
	si->mes = NULL;
	amd_ih7_free_lost(si->ih);
	si->ih = NULL;
	if (si->gart_up) {
		amd_gmc12_gart_disable(&si->gt);
		si->gart_up = false;
	}

	pci_enable_busmaster(sc->dev);
	si->dma_off = false;
	si->link.failed = false;
	/*
	 * As at attach (pci.c), the PSP load's result is not the verdict: its
	 * RLC autoload completes only once the SMU has enabled its features
	 * (smu_start), so the load reports "NOT complete" (ETIMEDOUT) on every
	 * healthy bring-up. Box run ce098609 gave up here on a healthy card.
	 * si_up's dispatch self-test and idle proof decide.
	 */
	err = amd_psp_bootload_on(sc, si->vram);
	if (err != 0)
		device_printf(sc->dev, "si: re-init: PSP load returned %d "
		    "(as at attach; the SMU start completes the RLC "
		    "autoload)\n", err);
	step = "SMU start and idle proof";
	err = smu_start(&si->link, si->vram, si->table_mc, &si->ifver);
	if (err == 0)
		err = si_up(si, false, &step);
	if (err != 0) {
		device_printf(sc->dev, "si: GPU re-init %u failed at %s (%d); "
		    "the GPU stays lost\n", si->reinits, step, err);
		if (!si->link.failed)
			(void)amd_smu_mode1_reset(sc);
		pci_disable_busmaster(sc->dev);
		si->dma_off = true;
		sx_xunlock(&si->lock);
		return (err);
	}
	if (si->gfx_holds > 0) {
		(void)smu_send(&si->link, SMU_DISALLOW_GFXOFF, 0, NULL, false);
		for (us = 0; us < GC_WAIT_US &&
		    gc_rd(sc, 0, GC12_GB_ADDR_CONFIG) == 0; us += 100)
			DELAY(100);
		si_set_cgcg_locked(si, false);
	}
	si->lost = false;
	si->strikes = 0;
	si->resp_gfxoff_held = false;
	si_power_apply_adaptive_locked(si);
	/* The watcher stops itself once the card is lost: start it again. */
	taskqueue_enqueue_timeout(taskqueue_thread, &si->watch,
	    SI_WATCH_SECS * hz);
	device_printf(sc->dev, "si: GPU re-init %u of %u in this window: "
	    "PASS (MES up, kernel compute queue ready)\n", si->reinits,
	    max_r);
	sx_xunlock(&si->lock);
	return (0);
}

bool
amd_si_usable(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;

	return (si != NULL && !si->lost && !si->stopping && !si->link.failed);
}

int
amd_si_gfx_hold(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;
	int err = 0, us;

	if (si == NULL)
		return (ENXIO);
	sx_xlock(&si->lock);
	if (si->lost || si->link.failed) {
		sx_xunlock(&si->lock);
		return (EIO);
	}
	if (si->gfx_holds++ == 0) {
		if (si->gfxoff_pending) {
			(void)taskqueue_cancel_timeout(taskqueue_thread,
			    &si->gfxoff_task, NULL);
			si->gfxoff_pending = false;
			si_set_cgcg_locked(si, false);
		} else if (!si->resp_gfxoff_held) {
			err = smu_send_ex(&si->link, SMU_DISALLOW_GFXOFF, 0,
			    NULL, false, true) == SMU_RESP_OK ? 0 : EIO;
			for (us = 0; err == 0 && us < GC_WAIT_US &&
			    gc_rd(sc, 0, GC12_GB_ADDR_CONFIG) == 0; us += 100)
				DELAY(100);
			if (err == 0 && us >= GC_WAIT_US)
				err = ETIMEDOUT;
			if (err == 0) {
				si_set_cgcg_locked(si, false);
			} else {
				device_printf(sc->dev, "si: DisallowGfxOff "
				    "failed (%d)\n", err);
				si->gfx_holds--;
			}
		}
	}
	sx_xunlock(&si->lock);
	return (err);
}

void
amd_si_gfx_release(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;
	int ticks;

	if (si == NULL)
		return;
	sx_xlock(&si->lock);
	KASSERT(si->gfx_holds > 0, ("si: GfxOff hold underflow"));
	if (--si->gfx_holds == 0 && !si->resp_gfxoff_held &&
	    !si->lost && !si->link.failed) {
		if (!si->stopping && si->gfxoff_delay_ms > 0) {
			si->gfxoff_pending = true;
			ticks = MAX(1, (si->gfxoff_delay_ms * hz + 999) / 1000);
			taskqueue_enqueue_timeout(taskqueue_thread,
			    &si->gfxoff_task, ticks);
		} else {
			(void)taskqueue_cancel_timeout(taskqueue_thread,
			    &si->gfxoff_task, NULL);
			si->gfxoff_pending = false;
			si_set_cgcg_locked(si, true);
			si_set_soft_min_locked(si, false);
			si_set_workload_locked(si, SMU14_WL_DEFAULT);
			(void)smu_send_ex(&si->link, SMU_ALLOW_GFXOFF, 0, NULL,
			    false, true);
		}
	}
	sx_xunlock(&si->lock);
}

int
amd_si_power_lease_acquire(struct atrium_amd_softc *sc, uint64_t lease_id,
    uint32_t ttl_ms)
{
	struct amd_si *si = sc->si;
	sbintime_t now, exp;
	int empty = -1, found = -1;

	if (si == NULL || lease_id == 0 || ttl_ms < 5000 || ttl_ms > 10000)
		return (EINVAL);
	sx_xlock(&si->lock);
	if (si->stopping || si->lost || si->link.failed) {
		sx_xunlock(&si->lock);
		return (ENXIO);
	}
	now = sbinuptime();
	(void)si_sweep_leases_locked(si, now, NULL);
	exp = now + (sbintime_t)ttl_ms * SBT_1MS;
	for (int i = 0; i < SI_RESP_LEASES_MAX; i++) {
		if (si->lease_ids[i] == lease_id) {
			found = i;
			break;
		}
		if (si->lease_ids[i] == 0 && empty < 0)
			empty = i;
	}
	if (found >= 0)
		si->lease_exp[found] = exp;
	else if (empty >= 0) {
		si->lease_ids[empty] = lease_id;
		si->lease_exp[empty] = exp;
	} else {
		sx_xunlock(&si->lock);
		return (ENOSPC);
	}
	si_power_apply_adaptive_locked(si);
	sx_xunlock(&si->lock);
	return (0);
}

void
amd_si_power_lease_release(struct atrium_amd_softc *sc, uint64_t lease_id)
{
	struct amd_si *si = sc->si;

	if (si == NULL || lease_id == 0)
		return;
	sx_xlock(&si->lock);
	for (u_int i = 0; i < SI_RESP_LEASES_MAX; i++) {
		if (si->lease_ids[i] == lease_id) {
			si->lease_ids[i] = 0;
			si->lease_exp[i] = 0;
		}
	}
	if (!si->stopping)
		si_power_apply_adaptive_locked(si);
	sx_xunlock(&si->lock);
}

void
amd_si_power_note_submit(struct atrium_amd_softc *sc, uint32_t depth,
    bool progress)
{
	struct amd_si *si = sc->si;
	int tks;

	if (si == NULL)
		return;
	sx_xlock(&si->lock);
	if (si->stopping || si->lost || si->link.failed) {
		sx_xunlock(&si->lock);
		return;
	}
	si->submit_depth = depth;
	if (progress) {
		si->last_submit_at = sbinuptime();
		si->submit_active = true;
		tks = MAX(1, (SI_SUBMIT_INACTIVITY_MS * hz + 999) / 1000);
		(void)taskqueue_cancel_timeout(taskqueue_thread,
		    &si->submit_idle_task, NULL);
		taskqueue_enqueue_timeout(taskqueue_thread,
		    &si->submit_idle_task, tks);
	}
	si_power_apply_adaptive_locked(si);
	sx_xunlock(&si->lock);
}

void
amd_si_power_set_energy_limited(struct atrium_amd_softc *sc, bool limited)
{
	struct amd_si *si = sc->si;

	if (si == NULL)
		return;
	sx_xlock(&si->lock);
	if (si->energy_cap_limited != limited) {
		si->energy_cap_limited = limited;
		si_power_apply_adaptive_locked(si);
	}
	sx_xunlock(&si->lock);
}

uint64_t
amd_si_energy_demand_mw(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc != NULL ? sc->si : NULL;

	if (si == NULL || atomic_load_int(&si->energy_stopping) != 0 || si->lost)
		return (0);
	return (atomic_load_64(&si->cached_power_mw));
}

void
amd_si_energy_actuate(struct atrium_amd_softc *sc, uint64_t mw, int posture)
{
	struct amd_si *si = sc != NULL ? sc->si : NULL;
	uint64_t prev_mw;
	int prev_posture;

	if (si == NULL || atomic_load_int(&si->energy_stopping) != 0)
		return;
	if (posture < 0)
		posture = 0;
	if (posture > 10)
		posture = 10;
	prev_mw = atomic_load_64(&si->fed_budget_mw);
	prev_posture = atomic_load_int(&si->fed_posture);
	if (prev_mw == mw && prev_posture == posture)
		return;
	atomic_store_64(&si->fed_budget_mw, mw);
	atomic_store_int(&si->fed_posture, posture);
	if (atomic_load_int(&si->energy_stopping) == 0)
		taskqueue_enqueue(taskqueue_thread, &si->energy_task);
}

void
amd_si_power_thermal_alert(struct atrium_amd_softc *sc, uint32_t iv0 __unused,
    uint32_t iv4 __unused)
{
	struct amd_si *si = sc != NULL ? sc->si : NULL;

	if (si == NULL || atomic_load_int(&si->energy_stopping) != 0)
		return;
	atomic_add_32(&si->thermal_ih_count, 1);
	atomic_store_int(&si->thermal_alert_pending, 1);
	if (atomic_load_int(&si->energy_stopping) == 0)
		taskqueue_enqueue(taskqueue_thread, &si->energy_task);
}

int
amd_si_set_reset_budget(struct atrium_amd_softc *sc, uint32_t count,
    uint32_t window_s)
{
	struct amd_si *si = sc != NULL ? sc->si : NULL;

	if (count == 0 || window_s == 0 || count > 64 || window_s > 86400)
		return (EINVAL);
	if (si == NULL)
		return (0);
	sx_xlock(&si->lock);
	si->reinit_max = count;
	si->reinit_window_s = window_s;
	sx_xunlock(&si->lock);
	return (0);
}

/* Detach: everything down, idle proven, the caller resets the card. */
void
amd_si_detach(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;

	if (si == NULL)
		return;
	atomic_store_int(&si->energy_stopping, 1);
	sx_xlock(&si->lock);
	si->stopping = true;
	sx_xunlock(&si->lock);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->watch,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->watch);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->gfxoff_task,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->gfxoff_task);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->lease_task,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->lease_task);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->submit_idle_task,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->submit_idle_task);
	taskqueue_drain(taskqueue_thread, &si->energy_task);
	if (!si->lost && !si->link.failed) {
		si_down(si, true);
		if (smu_sample(&si->link, si->vram, si->ifver, 5,
		    "detached"))
			device_printf(sc->dev, "si: card proven idle at "
			    "detach\n");
		else
			device_printf(sc->dev, "si: card NOT idle at detach\n");
		if (!si->link.failed)
			(void)smu_send_ex(&si->link,
			    SMU_PREPARE_MP1_FOR_UNLOAD, 0, NULL, true, false);
	} else
		device_printf(sc->dev, "si: detach after the GPU was taken "
		    "down (%s)\n", si->lost ? "watcher reset it" :
		    "SMU link failed");
	if (si->ih != NULL)
		amd_ih7_vector_off(si->ih);	/* the vector, at least */
	if (si->mes != NULL || si->ih != NULL)
		device_printf(sc->dev, "si: MES/IH blocks of a card reset "
		    "under the client node are leaked, not freed (the IH "
		    "vector was released)\n");
	/* A doorbell BAR parked by a re-init that failed. */
	amd_mes12_db_release(sc);
	bus_release_resource(sc->dev, SYS_RES_MEMORY, si->vram_rid, si->vram);
	sc->si = NULL;
	sx_destroy(&si->lock);
	free(si, M_DEVBUF);
	device_printf(sc->dev, "si: stage 5a: detached\n");
}

void
amd_si_suspend(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;

	if (si == NULL)
		return;
	atomic_store_int(&si->energy_stopping, 1);
	sx_xlock(&si->lock);
	si->stopping = true;
	sx_xunlock(&si->lock);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->watch,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->watch);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->gfxoff_task,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->gfxoff_task);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->lease_task,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->lease_task);
	while (taskqueue_cancel_timeout(taskqueue_thread, &si->submit_idle_task,
	    NULL) != 0)
		taskqueue_drain_timeout(taskqueue_thread, &si->submit_idle_task);
	taskqueue_drain(taskqueue_thread, &si->energy_task);
	if (!si->lost && !si->link.failed) {
		si_down(si, true);
		if (!si->link.failed)
			(void)smu_send_ex(&si->link,
			    SMU_PREPARE_MP1_FOR_UNLOAD, 0, NULL, true, false);
	}
	if (si->ih != NULL)
		amd_ih7_vector_off(si->ih);
}

void
amd_si_resume(struct atrium_amd_softc *sc)
{
	struct amd_si *si = sc->si;
	u_int max_r, saved_reinits;
	bool saved_lost;

	if (si == NULL)
		return;
	sx_xlock(&si->lock);
	si->stopping = false;
	saved_lost = si->lost;
	saved_reinits = si->reinits;
	max_r = si->reinit_max != 0 ? si->reinit_max : SI_REINIT_MAX;
	if (!saved_lost && !si->link.failed && si->reinits >= max_r && max_r > 0)
		si->reinits = max_r - 1;
	sx_xunlock(&si->lock);
	atomic_store_int(&si->energy_stopping, 0);

	if (!saved_lost && !si->link.failed) {
		if (amd_si_reinit(sc) == 0) {
			sx_xlock(&si->lock);
			si->reinits = saved_reinits;
			sx_xunlock(&si->lock);
		}
	}
}
