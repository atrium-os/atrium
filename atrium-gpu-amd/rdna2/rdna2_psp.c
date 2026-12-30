/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_psp.c — the platform PSP (MP0 13.0.5) from the RDNA2 iGPU's side
 * (docs/spec/atrium-gpu-amd-rdna2.md stage 1).
 *
 * On an APU the PSP is the platform's: its sOS is already running when the
 * driver arrives, so there is no bootloader sequence. The driver creates a
 * kernel-mode (KM) ring in the carve-out, submits GFX commands through it,
 * and destroys it again on detach so the next driver finds the PSP as the
 * platform left it.
 *
 * Buffers live in the carve-out at fixed offsets inside BAR0 (the CPU writes
 * them through BAR0, the PSP reads them at MC = FB_LOCATION_BASE << 24 +
 * offset); every CPU write is followed by an HDP flush so the PSP sees it.
 * The register and command layouts are the MIT-licensed psp_v13_0.c /
 * psp_gfx_if.h ones, as in the RDNA4 module's psp.c; nothing is shared with
 * it (design §5.4).
 */
#include "rdna2.h"

#include <sys/endian.h>
#include <sys/firmware.h>

/* MP0 13.0.x mailboxes, dwords in segment 0 (mp_13_0_2_offset.h). */
#define PSP_C2PMSG_64		0x80	/* ring control: command / response */
#define PSP_C2PMSG_67		0x83	/* KM ring write pointer (dwords) */
#define PSP_C2PMSG_69		0x85	/* ring address lo */
#define PSP_C2PMSG_70		0x86	/* ring address hi */
#define PSP_C2PMSG_71		0x87	/* ring size */
#define PSP_C2PMSG_81		0x91	/* sOS sign of life */
#define PSP_TOS_RESP		0x80000000u
#define PSP_TOS_MASK		0x8000ffffu	/* response flag + status */
#define PSP_RING_TYPE_KM	2
#define PSP_CTRL_DESTROY_RINGS	0x30000u
#define PSP_WAIT_US		2000000
#define PSP_CMD_WAIT_US		5000000

/* NBIF 7.2-7.5 HDP flush (nbio_7_2_0_offset.h), segment 2; read-back. */
#define NBIO72_HDP_MEM_COHERENCY_FLUSH_CNTL	0x00f7
#define RCC_CONFIG_MEMSIZE			(0xde3 * 4)

/* MMHUB 2.3/2.4, segment 1: the carve-out's place in the MC space. */
#define MMHUB23_FB_LOCATION_BASE	0x08ec
#define MMHUB23_FB_BASE_MASK		0x00ffffffu	/* 16 MiB units */
#define MMHUB23_FB_OFFSET		0x08d7	/* carve-out system PA >> 24 */

/* Carve-out layout (bytes from its start, inside BAR0). */
#define PSP_BUF_OFF		(64u << 20)	/* firmware image staging */
#define PSP_BUF_SIZE		(1u << 20)
#define PSP_RING_OFF		(PSP_BUF_OFF + PSP_BUF_SIZE)
#define PSP_RING_SIZE		0x1000u
#define PSP_CMD_OFF		(PSP_RING_OFF + PSP_RING_SIZE)
#define PSP_CMD_SIZE		0x1000u
#define PSP_FENCE_OFF		(PSP_CMD_OFF + PSP_CMD_SIZE)
#define PSP_LAYOUT_END		(PSP_FENCE_OFF + 0x1000u)
/* The TMR: 1 MiB aligned, well below the discovery table at the top. */
#define PSP_TMR_OFF		(128u << 20)
#define PSP_TMR_MAX		(64u << 20)

/* struct psp_gfx_cmd_resp (psp_gfx_if.h): 1 KiB, response at 864. */
#define GFX_CMD_BUF_VERSION	1
#define GFX_CMD_BUF_LEN		1024
#define GFX_CMD_OFF_SIZE	0
#define GFX_CMD_OFF_VERSION	4
#define GFX_CMD_OFF_ID		8
#define GFX_CMD_OFF_CMD		28
#define GFX_CMD_OFF_RESP	864
#define GFX_RESP_OFF_STATUS	0
#define GFX_RESP_OFF_TMR_SIZE	16
#define GFX_CMD_ID_SETUP_TMR	0x05
#define GFX_CMD_ID_LOAD_IP_FW	0x06
#define GFX_CMD_ID_DESTROY_TMR	0x07
#define GFX_CMD_ID_LOAD_TOC	0x20
#define GFX_CMD_ID_AUTOLOAD_RLC	0x21
#define TMR_VIRT_PHY_ADDR	(1u << 1)	/* setup_tmr bitfield */
/* struct psp_gfx_rb_frame: 64 bytes. */
#define RB_FRAME_LEN		64
#define RB_OFF_CMD_LO		0
#define RB_OFF_CMD_HI		4
#define RB_OFF_CMD_SIZE		8
#define RB_OFF_FENCE_LO		12
#define RB_OFF_FENCE_HI		16
#define RB_OFF_FENCE_VAL	20

static bus_size_t
psp_reg(struct rdna2_softc *sc, uint32_t dw)
{
	return (((bus_size_t)sc->ip.mp0.base[0] + dw) * 4);
}

static int
psp_wait(struct rdna2_softc *sc, uint32_t dw, uint32_t mask, uint32_t want)
{
	uint32_t v = 0;
	int us;

	for (us = 0; us < PSP_WAIT_US; us += 100) {
		v = rdna2_rreg(sc, psp_reg(sc, dw));
		if ((v & mask) == want)
			return (0);
		DELAY(100);
	}
	device_printf(sc->dev, "psp: timeout on C2PMSG %#x (last %#x)\n", dw,
	    v);
	return (ETIMEDOUT);
}

void
rdna2_hdp_flush(struct rdna2_softc *sc)
{
	bus_size_t b = (bus_size_t)sc->ip.nbif.base[2];

	rdna2_wreg(sc, (b + NBIO72_HDP_MEM_COHERENCY_FLUSH_CNTL) * 4, 0);
	(void)rdna2_rreg(sc, RCC_CONFIG_MEMSIZE);
}

static int
psp_ring_destroy(struct rdna2_softc *sc)
{
	int err;

	RDNA2_STEP("psp ring destroy", 0, 0);
	rdna2_wreg(sc, psp_reg(sc, PSP_C2PMSG_64), PSP_CTRL_DESTROY_RINGS);
	DELAY(20000);
	err = psp_wait(sc, PSP_C2PMSG_64, PSP_TOS_MASK, PSP_TOS_RESP);
	device_printf(sc->dev, "psp: rings destroyed%s (C2PMSG_64 %#x)\n",
	    err == 0 ? "" : " (no response)",
	    rdna2_rreg(sc, psp_reg(sc, PSP_C2PMSG_64)));
	return (err);
}

static int
psp_ring_create(struct rdna2_softc *sc)
{
	uint64_t ring_mc = sc->fb_mc + PSP_RING_OFF;
	int err;

	err = psp_wait(sc, PSP_C2PMSG_64, PSP_TOS_RESP, PSP_TOS_RESP);
	if (err != 0) {
		device_printf(sc->dev, "psp: sOS not ready for a ring\n");
		return (err);
	}
	bus_set_region_4(sc->vram, PSP_RING_OFF, 0, PSP_RING_SIZE / 4);
	rdna2_hdp_flush(sc);
	rdna2_wreg(sc, psp_reg(sc, PSP_C2PMSG_69), (uint32_t)ring_mc);
	rdna2_wreg(sc, psp_reg(sc, PSP_C2PMSG_70), (uint32_t)(ring_mc >> 32));
	rdna2_wreg(sc, psp_reg(sc, PSP_C2PMSG_71), PSP_RING_SIZE);
	rdna2_wreg(sc, psp_reg(sc, PSP_C2PMSG_64), PSP_RING_TYPE_KM << 16);
	DELAY(20000);
	err = psp_wait(sc, PSP_C2PMSG_64, PSP_TOS_MASK, PSP_TOS_RESP);
	device_printf(sc->dev, "psp: KM ring at MC %#jx %s (C2PMSG_64 %#x)\n",
	    (uintmax_t)ring_mc, err == 0 ? "created" : "NOT created",
	    rdna2_rreg(sc, psp_reg(sc, PSP_C2PMSG_64)));
	return (err);
}

/*
 * Write a GFX command (`cmd_id`, `nargs` dwords of its union) at PSP_CMD_OFF,
 * put one frame on the KM ring, wait for the fence and return the response
 * status in *status. The response is pre-filled with a pattern so fields the
 * PSP leaves alone stand out.
 */
static int
psp_cmd(struct rdna2_softc *sc, uint32_t cmd_id, const uint32_t *args,
    int nargs, uint32_t *status)
{
	uint8_t frame[RB_FRAME_LEN];
	uint64_t cmd_mc = sc->fb_mc + PSP_CMD_OFF;
	uint64_t fence_mc = sc->fb_mc + PSP_FENCE_OFF;
	uint32_t wptr, slot, fence;
	int k, us;

	fence = ++sc->psp_fence;
	bus_set_region_4(sc->vram, PSP_CMD_OFF, 0, PSP_CMD_SIZE / 4);
	bus_write_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_SIZE, GFX_CMD_BUF_LEN);
	bus_write_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_VERSION,
	    GFX_CMD_BUF_VERSION);
	bus_write_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_ID, cmd_id);
	for (k = 0; k < nargs; k++)
		bus_write_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_CMD + 4 * k,
		    args[k]);
	bus_set_region_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_RESP, 0xdeadbeef,
	    (GFX_CMD_BUF_LEN - GFX_CMD_OFF_RESP) / 4);
	bus_write_4(sc->vram, PSP_FENCE_OFF, 0);

	memset(frame, 0, sizeof(frame));
	le32enc(frame + RB_OFF_CMD_LO, (uint32_t)cmd_mc);
	le32enc(frame + RB_OFF_CMD_HI, (uint32_t)(cmd_mc >> 32));
	le32enc(frame + RB_OFF_CMD_SIZE, GFX_CMD_BUF_LEN);
	le32enc(frame + RB_OFF_FENCE_LO, (uint32_t)fence_mc);
	le32enc(frame + RB_OFF_FENCE_HI, (uint32_t)(fence_mc >> 32));
	le32enc(frame + RB_OFF_FENCE_VAL, fence);

	wptr = rdna2_rreg(sc, psp_reg(sc, PSP_C2PMSG_67));
	slot = (wptr % (PSP_RING_SIZE / 4)) / (RB_FRAME_LEN / 4);
	bus_write_region_1(sc->vram, PSP_RING_OFF + slot * RB_FRAME_LEN,
	    frame, sizeof(frame));
	rdna2_hdp_flush(sc);
	RDNA2_STEP("psp>", cmd_id, fence);
	rdna2_wreg(sc, psp_reg(sc, PSP_C2PMSG_67),
	    (wptr + RB_FRAME_LEN / 4) % (PSP_RING_SIZE / 4));

	for (us = 0; us < PSP_CMD_WAIT_US; us += 200) {
		if (bus_read_4(sc->vram, PSP_FENCE_OFF) == fence)
			break;
		DELAY(200);
	}
	*status = bus_read_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_RESP +
	    GFX_RESP_OFF_STATUS);
	RDNA2_STEP("psp<", cmd_id, *status);
	if (us >= PSP_CMD_WAIT_US) {
		device_printf(sc->dev, "psp: command %#x timed out (wptr %#x, "
		    "fence %#x, want %#x)\n", cmd_id, wptr,
		    bus_read_4(sc->vram, PSP_FENCE_OFF), fence);
		return (ETIMEDOUT);
	}
	return (0);
}

/* LOAD_TOC: the PSP reads the APU's table of contents, answers the TMR size. */
static int
psp_load_toc(struct rdna2_softc *sc)
{
	const struct firmware *fw;
	char name[64];
	uint32_t off, size, status, args[3];
	uint64_t mc = sc->fb_mc + PSP_BUF_OFF;
	int err;

	snprintf(name, sizeof(name), "amdgpu/psp_%u_%u_%u_toc.bin",
	    sc->ip.mp0.major, sc->ip.mp0.minor, sc->ip.mp0.rev);
	fw = firmware_get_flags(name, FIRMWARE_GET_NOWARN);
	if (fw == NULL) {
		device_printf(sc->dev, "psp: no /boot/firmware/%s\n", name);
		return (ENOENT);
	}
	if (atrium_rdna2_psp_toc(fw->data, fw->datasize, &off, &size) != 0 ||
	    size == 0 || size > PSP_BUF_SIZE) {
		device_printf(sc->dev, "psp: %s refused\n", name);
		firmware_put(fw, FIRMWARE_UNLOAD);
		return (EINVAL);
	}
	bus_set_region_4(sc->vram, PSP_BUF_OFF, 0, PSP_BUF_SIZE / 4);
	bus_write_region_1(sc->vram, PSP_BUF_OFF,
	    (const uint8_t *)fw->data + off, size);
	firmware_put(fw, FIRMWARE_UNLOAD);
	rdna2_hdp_flush(sc);

	args[0] = (uint32_t)mc;
	args[1] = (uint32_t)(mc >> 32);
	args[2] = size;
	err = psp_cmd(sc, GFX_CMD_ID_LOAD_TOC, args, 3, &status);
	sc->tmr_size = bus_read_4(sc->vram, PSP_CMD_OFF + GFX_CMD_OFF_RESP +
	    GFX_RESP_OFF_TMR_SIZE);
	device_printf(sc->dev, "psp: LOAD_TOC (%s, %u bytes): %s, status %#x, "
	    "TMR size %#x (%u KiB)\n", name, size, err == 0 ? "done" : "failed",
	    status, sc->tmr_size, sc->tmr_size >> 10);
	if (err != 0)
		return (err);
	return (status != 0 ? EIO : 0);
}

/* SETUP_TMR: the PSP's trusted region, at PSP_TMR_OFF in the carve-out. */
static int
psp_setup_tmr(struct rdna2_softc *sc)
{
	uint32_t size, status, args[6];
	uint64_t mc, pa;
	int err;

	size = roundup2(sc->tmr_size, 1u << 20);
	if (size == 0 || size > PSP_TMR_MAX ||
	    PSP_TMR_OFF + (uint64_t)size > ((uint64_t)sc->vram_mib << 20) -
	    (1u << 20)) {
		device_printf(sc->dev, "psp: TMR size %#x does not fit\n",
		    sc->tmr_size);
		return (EINVAL);
	}
	mc = sc->fb_mc + PSP_TMR_OFF;
	pa = sc->fb_pa + PSP_TMR_OFF;
	args[0] = (uint32_t)mc;
	args[1] = (uint32_t)(mc >> 32);
	args[2] = size;
	args[3] = TMR_VIRT_PHY_ADDR;
	args[4] = (uint32_t)pa;
	args[5] = (uint32_t)(pa >> 32);
	err = psp_cmd(sc, GFX_CMD_ID_SETUP_TMR, args, 6, &status);
	device_printf(sc->dev, "psp: SETUP_TMR %u MiB at MC %#jx (PA %#jx): "
	    "%s, status %#x\n", size >> 20, (uintmax_t)mc, (uintmax_t)pa,
	    err == 0 ? "done" : "failed", status);
	if (err == 0 && status == 0)
		sc->tmr_set = true;
	return (err != 0 ? err : (status != 0 ? EIO : 0));
}

static int
psp_destroy_tmr(struct rdna2_softc *sc)
{
	uint32_t status;
	int err;

	err = psp_cmd(sc, GFX_CMD_ID_DESTROY_TMR, NULL, 0, &status);
	device_printf(sc->dev, "psp: DESTROY_TMR: %s, status %#x\n",
	    err == 0 ? "done" : "failed", status);
	sc->tmr_set = false;
	return (err != 0 ? err : (status != 0 ? EIO : 0));
}

/* LOAD_IP_FW of one image already copied to PSP_BUF_OFF. */
static int
psp_load_ip_fw(struct rdna2_softc *sc, uint32_t fw_type, uint32_t size,
    uint32_t *status)
{
	uint64_t mc = sc->fb_mc + PSP_BUF_OFF;
	uint32_t args[4];

	args[0] = (uint32_t)mc;
	args[1] = (uint32_t)(mc >> 32);
	args[2] = size;
	args[3] = fw_type;
	return (psp_cmd(sc, GFX_CMD_ID_LOAD_IP_FW, args, 4, status));
}

/*
 * Every GC 10.3 and SDMA image through LOAD_IP_FW, in amdgpu's order. Files
 * are named by IP version from discovery, never by chip name.
 */
static int
psp_load_gfx10(struct rdna2_softc *sc)
{
	static const struct {
		uint32_t	kind;	/* atrium_rdna2_gfx10_plan kind */
		const char	*part;	/* gc_<v>_<part>.bin, or NULL: SDMA */
	} files[] = {
		{ 0, NULL }, { 1, "ce" }, { 2, "pfp" }, { 3, "me" },
		{ 4, "mec" }, { 5, "mec2" }, { 6, "rlc" },
	};
	struct rdna2_ip_image img[RDNA2_GFX10_MAX_IMAGES];
	const struct firmware *fw;
	char name[64];
	uint32_t status;
	u_int f;
	int n, i, err = 0, loaded = 0;

	for (f = 0; f < nitems(files) && err == 0; f++) {
		if (files[f].part == NULL)
			snprintf(name, sizeof(name), "amdgpu/sdma_%u_%u_%u.bin",
			    sc->ip.sdma0.major, sc->ip.sdma0.minor,
			    sc->ip.sdma0.rev);
		else
			snprintf(name, sizeof(name), "amdgpu/gc_%u_%u_%u_%s.bin",
			    sc->ip.gc.major, sc->ip.gc.minor, sc->ip.gc.rev,
			    files[f].part);
		fw = firmware_get_flags(name, FIRMWARE_GET_NOWARN);
		if (fw == NULL) {
			device_printf(sc->dev, "psp: no /boot/firmware/%s\n",
			    name);
			return (ENOENT);
		}
		n = atrium_rdna2_gfx10_plan(files[f].kind, fw->data,
		    fw->datasize, img, nitems(img));
		if (n <= 0) {
			device_printf(sc->dev, "psp: %s refused (%d)\n", name, n);
			firmware_put(fw, FIRMWARE_UNLOAD);
			return (EINVAL);
		}
		for (i = 0; i < n; i++) {
			if (img[i].size > PSP_BUF_SIZE) {
				err = EFBIG;
				break;
			}
			bus_set_region_4(sc->vram, PSP_BUF_OFF, 0,
			    PSP_BUF_SIZE / 4);
			bus_write_region_1(sc->vram, PSP_BUF_OFF,
			    (const uint8_t *)fw->data + img[i].offset,
			    img[i].size);
			rdna2_hdp_flush(sc);
			err = psp_load_ip_fw(sc, img[i].fw_type, img[i].size,
			    &status);
			device_printf(sc->dev, "psp: LOAD_IP_FW %s type %u, %u "
			    "bytes: %s, status %#x\n", name, img[i].fw_type,
			    img[i].size, err == 0 ? "done" : "failed", status);
			if (err == 0 && status != 0)
				err = EIO;
			if (err != 0)
				break;
			loaded++;
		}
		firmware_put(fw, FIRMWARE_UNLOAD);
	}
	device_printf(sc->dev, "psp: %d images loaded%s\n", loaded,
	    err == 0 ? "" : " before a failure");
	return (err);
}

static int
psp_autoload_rlc(struct rdna2_softc *sc)
{
	uint32_t status;
	int err;

	err = psp_cmd(sc, GFX_CMD_ID_AUTOLOAD_RLC, NULL, 0, &status);
	device_printf(sc->dev, "psp: AUTOLOAD_RLC: %s, status %#x\n",
	    err == 0 ? "done" : "failed", status);
	return (err != 0 ? err : (status != 0 ? EIO : 0));
}

/*
 * Bring the PSP to "KM ring up, TOC loaded", then, by `level`: 2 adds
 * SETUP_TMR, 3 every GFX/SDMA image, 4 RLC autoload. Refuses, before any
 * write, a part whose PSP, MMHUB or NBIF version this file has no layout for.
 */
int
rdna2_psp_start(struct rdna2_softc *sc, int level)
{
	struct rdna2_ip_info *ip = &sc->ip;
	bus_size_t lim = rman_get_size(sc->regs);
	uint32_t fb;
	int err;

	if (!(ip->mp0.present && ip->mp0.major == 13 && ip->mp0.minor == 0 &&
	    ip->mp0.rev == 5 && ip->mp0.nbase >= 1) ||
	    !(ip->mmhub.present && ip->mmhub.major == 2 &&
	    (ip->mmhub.minor == 3 || ip->mmhub.minor == 4) &&
	    ip->mmhub.nbase >= 2) ||
	    !(ip->nbif.present && ip->nbif.major == 7 && ip->nbif.minor >= 2 &&
	    ip->nbif.minor <= 5 && ip->nbif.nbase >= 3)) {
		device_printf(sc->dev, "psp: PSP %u.%u.%u / MMHUB %u.%u / NBIF "
		    "%u.%u: no layout here; not touching the PSP\n",
		    ip->mp0.major, ip->mp0.minor, ip->mp0.rev, ip->mmhub.major,
		    ip->mmhub.minor, ip->nbif.major, ip->nbif.minor);
		return (ENOTSUP);
	}
	if (psp_reg(sc, PSP_C2PMSG_81) + 4 > lim ||
	    ((bus_size_t)ip->mmhub.base[1] + MMHUB23_FB_LOCATION_BASE) * 4 + 4 >
	    lim ||
	    ((bus_size_t)ip->nbif.base[2] + NBIO72_HDP_MEM_COHERENCY_FLUSH_CNTL) *
	    4 + 4 > lim)
		return (ENXIO);
	if (rdna2_rreg(sc, psp_reg(sc, PSP_C2PMSG_81)) == 0) {
		device_printf(sc->dev, "psp: platform sOS not running\n");
		return (ENXIO);
	}

	sc->vram_rid = PCIR_BAR(0);
	sc->vram = bus_alloc_resource_any(sc->dev, SYS_RES_MEMORY,
	    &sc->vram_rid, RF_ACTIVE);
	if (sc->vram == NULL || rman_get_size(sc->vram) < PSP_LAYOUT_END) {
		device_printf(sc->dev, "psp: BAR0 (carve-out window) unusable\n");
		rdna2_psp_stop(sc);
		return (ENXIO);
	}
	fb = rdna2_rreg(sc, ((bus_size_t)ip->mmhub.base[1] +
	    MMHUB23_FB_LOCATION_BASE) * 4) & MMHUB23_FB_BASE_MASK;
	if (fb == 0) {
		device_printf(sc->dev, "psp: FB_LOCATION_BASE is 0\n");
		rdna2_psp_stop(sc);
		return (ENXIO);
	}
	sc->fb_mc = (uint64_t)fb << 24;
	sc->fb_pa = (uint64_t)(rdna2_rreg(sc, ((bus_size_t)ip->mmhub.base[1] +
	    MMHUB23_FB_OFFSET) * 4) & MMHUB23_FB_BASE_MASK) << 24;
	device_printf(sc->dev, "psp: carve-out at MC %#jx (PA %#jx), buffers "
	    "at +%#x\n", (uintmax_t)sc->fb_mc, (uintmax_t)sc->fb_pa,
	    PSP_BUF_OFF);

	/* A ring a previous driver left behind would refuse ours. */
	(void)psp_ring_destroy(sc);
	err = psp_ring_create(sc);
	if (err != 0) {
		rdna2_psp_stop(sc);
		return (err);
	}
	sc->psp_ring = true;
	err = psp_load_toc(sc);
	if (err == 0 && level >= 2)
		err = psp_setup_tmr(sc);
	if (err == 0 && level >= 3) {
		sc->gfx_loaded = true;	/* even a partial load needs a reset */
		err = psp_load_gfx10(sc);
	}
	if (err == 0 && level >= 4)
		err = psp_autoload_rlc(sc);
	if (err != 0)
		rdna2_psp_stop(sc);
	return (err);
}

/*
 * For a GFX reset under open clients (rdna2_recover.c): our TMR and ring
 * go, BAR0 stays mapped (the GART and page tables live in the carve-out).
 */
void
rdna2_psp_unload(struct rdna2_softc *sc)
{
	if (sc->psp_ring && sc->tmr_set)
		(void)psp_destroy_tmr(sc);
	if (sc->psp_ring) {
		(void)psp_ring_destroy(sc);
		sc->psp_ring = false;
	}
}

/* After the GFX reset: ring, TOC, TMR, every GFX/SDMA image, autoload. */
int
rdna2_psp_reload(struct rdna2_softc *sc)
{
	int err;

	if (sc->vram == NULL)
		return (ENXIO);
	(void)psp_ring_destroy(sc);
	if ((err = psp_ring_create(sc)) != 0)
		return (err);
	sc->psp_ring = true;
	if ((err = psp_load_toc(sc)) == 0 && (err = psp_setup_tmr(sc)) == 0) {
		sc->gfx_loaded = true;
		if ((err = psp_load_gfx10(sc)) == 0)
			err = psp_autoload_rlc(sc);
	}
	return (err);
}

/*
 * Was the PSP's last ring command a destroy? The driver sends one only with GFX
 * held on: at a detach, and for a moment in a bring-up or recovery. A cold start
 * and a guest powered off without a detach read otherwise. No GC access.
 */
bool
rdna2_psp_ring_gone(struct rdna2_softc *sc)
{
	uint64_t byte;
	uint32_t v;

	return (rdna2_reg(&sc->ip.mp0, 0, PSP_C2PMSG_64, &byte) &&
	    rdna2_read_any(sc, byte, &v) &&
	    (v & (PSP_TOS_RESP | 0xff0000u)) ==
	    (PSP_TOS_RESP | PSP_CTRL_DESTROY_RINGS));
}

/* Leave the PSP as the platform left it: no ring of ours. */
void
rdna2_psp_stop(struct rdna2_softc *sc)
{
	/*
	 * With GFX possibly down the ring stays: a destroyed one tells the next
	 * attach that GC registers are safe to touch (rdna2_psp_ring_gone).
	 */
	if (sc->psp_ring && sc->gfx_off) {
		device_printf(sc->dev, "psp: GFX may be down; the ring is left "
		    "for the next attach to see\n");
		sc->psp_ring = false;
	}
	if (sc->psp_ring && sc->tmr_set)
		(void)psp_destroy_tmr(sc);
	if (sc->psp_ring) {
		(void)psp_ring_destroy(sc);
		sc->psp_ring = false;
	}
	if (sc->vram != NULL)
		bus_release_resource(sc->dev, SYS_RES_MEMORY, sc->vram_rid,
		    sc->vram);
	sc->vram = NULL;
}
