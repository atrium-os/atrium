/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_pci.c — atrium_gpu_amd_rdna2.ko, the RDNA2 generation module
 * (docs/spec/atrium-gpu-amd-rdna2.md). Stage 1 skeleton: the PCI driver.
 *
 * Probe claims an AMD display function only when its IP discovery table says
 * GC 10.3, and then outbids the RDNA4 base module (BUS_PROBE_SPECIFIC over
 * its BUS_PROBE_DEFAULT); any other part is left alone. The decision is the
 * device's own description, never its PCI id.
 *
 * Attach maps BAR5, reads the discovery table again into the softc, checks
 * NBIO's indirect register pair against a register BAR5 also reaches, and
 * reports the pre-driver state of the PSP, SMU, MMHUB and GC. By default it
 * writes nothing but the MM_INDEX window and the PCIE_INDEX2 pointer, and it
 * never enables bus mastering; hw.atrium_rdna2.psp=1..4 brings up the PSP's
 * KM ring, TMR, microcode and RLC autoload (rdna2_psp.c).
 */
#include "rdna2.h"
#include "rdna2_fe.h"
#include "rdna2_gc.h"

#include <sys/priv.h>
#include <sys/sysctl.h>

/* SOC15 fixed offsets, needed before discovery (bytes in BAR5). */
#define MM_INDEX		0x0
#define MM_DATA			0x4
#define MM_INDEX_HI		0x18
#define RCC_CONFIG_MEMSIZE	(0xde3 * 4)	/* VRAM size in MiB */
#define DISCOVERY_OFFSET_FROM_TOP	(64u << 10)
#define DISCOVERY_SIZE		(10u << 10)

/* NBIO 7.2-7.5 (nbio_7_2_0_offset.h): PCIE_INDEX2 / PCIE_DATA2, segment 0. */
#define NBIO72_PCIE_INDEX2	0x000e
#define NBIO72_PCIE_DATA2	0x000f

/* MP0 13.0.x (dwords in segment 0). */
#define MP0_C2PMSG_64		0x80	/* ring mailbox, bit 31 = ready */
#define MP0_C2PMSG_81		0x91	/* sOS sign of life, non-zero = up */
/* MP1 13.0.5, the APU SMU (smu_v13_0_5_ppt.c), dwords from segment 0. */
/* MMHUB 2.3/2.4 (mmhub_2_3_0_offset.h), segment 1. */
#define MMHUB23_FB_LOCATION_BASE	0x08ec
#define MMHUB23_FB_LOCATION_TOP		0x08ed
/* GC 10.3 (gc_10_3_0_offset.h). */
#define GC103_GB_ADDR_CONFIG	0x13de	/* segment 0 */
#define GC103_CP_ME_CNTL	0x0f56	/* segment 0 */
#define GC103_CP_MEC_CNTL	0x0f55	/* segment 0 */

static MALLOC_DEFINE(M_RDNA2, "atrium_rdna2", "atrium RDNA2 driver");

static bool
rdna2_is_amd_display(device_t dev)
{
	return (pci_get_vendor(dev) == 0x1002 &&
	    pci_get_class(dev) == PCIC_DISPLAY);
}

/*
 * Read and parse the discovery table through the MM_INDEX window of `regs`.
 * 0, or ENXIO when this is not a part the table describes.
 */
static int
rdna2_read_discovery(struct resource *regs, struct rdna2_ip_info *ip,
    uint32_t *vram_mib, struct rdna2_gc_info *gc, bool *gc_ok)
{
	uint32_t memsize, *buf;
	uint64_t addr;
	u_int i;
	int err;

	if (rman_get_size(regs) < RCC_CONFIG_MEMSIZE + 4)
		return (ENXIO);
	memsize = bus_read_4(regs, RCC_CONFIG_MEMSIZE);
	if (memsize == 0 || memsize == 0xffffffff ||
	    ((uint64_t)memsize << 20) < DISCOVERY_OFFSET_FROM_TOP)
		return (ENXIO);

	buf = malloc(DISCOVERY_SIZE, M_RDNA2, M_WAITOK | M_ZERO);
	addr = ((uint64_t)memsize << 20) - DISCOVERY_OFFSET_FROM_TOP;
	for (i = 0; i < DISCOVERY_SIZE / 4; i++, addr += 4) {
		bus_write_4(regs, MM_INDEX,
		    ((uint32_t)addr & 0x7fffffff) | 0x80000000);
		bus_write_4(regs, MM_INDEX_HI, (uint32_t)(addr >> 31));
		buf[i] = bus_read_4(regs, MM_DATA);
	}
	err = atrium_rdna2_discovery_parse((const uint8_t *)buf,
	    DISCOVERY_SIZE, ip);
	if (gc != NULL)
		*gc_ok = err == 0 && atrium_rdna2_gc_info((const uint8_t *)buf,
		    DISCOVERY_SIZE, gc) == 0;
	free(buf, M_RDNA2);
	if (err != 0)
		return (ENXIO);
	*vram_mib = memsize;
	return (0);
}

static bool
rdna2_gc_is_ours(const struct rdna2_ip_info *ip)
{
	return (ip->gc.present && ip->gc.major == 10 && ip->gc.minor == 3);
}

static int
rdna2_probe(device_t dev)
{
	struct rdna2_ip_info ip;
	struct resource *regs;
	uint32_t mib;
	int rid, err;

	if (!rdna2_is_amd_display(dev))
		return (ENXIO);
	rid = PCIR_BAR(5);
	regs = bus_alloc_resource_any(dev, SYS_RES_MEMORY, &rid, RF_ACTIVE);
	if (regs == NULL)
		return (ENXIO);
	err = rdna2_read_discovery(regs, &ip, &mib, NULL, NULL);
	bus_release_resource(dev, SYS_RES_MEMORY, rid, regs);
	if (err != 0 || !rdna2_gc_is_ours(&ip))
		return (ENXIO);
	device_set_descf(dev, "Atrium AMD RDNA2 GPU (gfx10%x%x)", ip.gc.minor,
	    ip.gc.rev);
	return (BUS_PROBE_SPECIFIC);
}

/* Byte offset in BAR5 of register `reg` (dwords) in segment `seg` of `v`. */
bool
rdna2_reg(const struct rdna2_ip_ver *v, u_int seg, uint32_t reg,
    uint64_t *byte)
{
	if (!v->present || seg >= v->nbase)
		return (false);
	*byte = ((uint64_t)v->base[seg] + reg) * 4;
	return (true);
}

/* A register past BAR5, through PCIE_INDEX2/PCIE_DATA2. */
static uint32_t
rdna2_rreg_indirect(struct rdna2_softc *sc, uint64_t byte)
{
	uint32_t v;

	mtx_lock(&sc->ind_mtx);
	rdna2_wreg(sc, sc->pcie_index, (uint32_t)byte);
	(void)rdna2_rreg(sc, sc->pcie_index);	/* post the index write */
	v = rdna2_rreg(sc, sc->pcie_data);
	mtx_unlock(&sc->ind_mtx);
	return (v);
}

/*
 * Any register by byte address: direct inside BAR5, else indirect when the
 * pair is trusted. Returns false (and logs) when it cannot be reached.
 */
bool
rdna2_read_any(struct rdna2_softc *sc, uint64_t byte, uint32_t *v)
{
	if (byte + 4 <= rman_get_size(sc->regs)) {
		*v = rdna2_rreg(sc, (bus_size_t)byte);
		return (true);
	}
	if (!sc->indirect_ok || byte > UINT32_MAX - 4) {
		device_printf(sc->dev, "register %#jx unreachable\n",
		    (uintmax_t)byte);
		return (false);
	}
	*v = rdna2_rreg_indirect(sc, byte);
	return (true);
}

/*
 * NBIO's indirect pair, checked: RCC_CONFIG_MEMSIZE read both ways must
 * agree before any register past BAR5 is read through it.
 */
/* Write counterpart of rdna2_read_any. */
bool
rdna2_write_any(struct rdna2_softc *sc, uint64_t byte, uint32_t v)
{
	if (byte + 4 <= rman_get_size(sc->regs)) {
		rdna2_wreg(sc, (bus_size_t)byte, v);
		return (true);
	}
	if (!sc->indirect_ok || byte > UINT32_MAX - 4) {
		device_printf(sc->dev, "register %#jx unreachable\n",
		    (uintmax_t)byte);
		return (false);
	}
	mtx_lock(&sc->ind_mtx);
	rdna2_wreg(sc, sc->pcie_index, (uint32_t)byte);
	(void)rdna2_rreg(sc, sc->pcie_index);
	rdna2_wreg(sc, sc->pcie_data, v);
	(void)rdna2_rreg(sc, sc->pcie_data);	/* post the data write */
	mtx_unlock(&sc->ind_mtx);
	return (true);
}

static void
rdna2_indirect_init(struct rdna2_softc *sc)
{
	const struct rdna2_ip_ver *nb = &sc->ip.nbif;
	uint32_t direct, ind;

	sc->indirect_ok = false;
	if (!nb->present || nb->major != 7 || nb->minor < 2 || nb->minor > 5 ||
	    nb->nbase < 1) {
		device_printf(sc->dev, "NBIF %u.%u: no indirect pair known\n",
		    nb->major, nb->minor);
		return;
	}
	sc->pcie_index = ((bus_size_t)nb->base[0] + NBIO72_PCIE_INDEX2) * 4;
	sc->pcie_data = ((bus_size_t)nb->base[0] + NBIO72_PCIE_DATA2) * 4;
	if (sc->pcie_data + 4 > rman_get_size(sc->regs))
		return;
	direct = rdna2_rreg(sc, RCC_CONFIG_MEMSIZE);
	ind = rdna2_rreg_indirect(sc, RCC_CONFIG_MEMSIZE);
	if (ind != direct) {
		device_printf(sc->dev, "indirect pair self-check failed "
		    "(%#x != %#x): registers past BAR5 stay unread\n", ind,
		    direct);
		return;
	}
	sc->indirect_ok = true;
}

static void
rdna2_ip_print(struct rdna2_softc *sc, const char *name,
    const struct rdna2_ip_ver *v)
{
	if (v->present)
		device_printf(sc->dev, "  %-7s %u.%u.%u (%u segments, base0 "
		    "%#x)\n", name, v->major, v->minor, v->rev, v->nbase,
		    v->base[0]);
	else
		device_printf(sc->dev, "  %-7s absent\n", name);
}

static void
rdna2_report(struct rdna2_softc *sc, const char *name,
    const struct rdna2_ip_ver *ip, u_int seg, uint32_t reg)
{
	uint64_t byte;
	uint32_t v;

	if (!rdna2_reg(ip, seg, reg, &byte)) {
		device_printf(sc->dev, "  %-26s no segment %u\n", name, seg);
		return;
	}
	if (rdna2_read_any(sc, byte, &v))
		device_printf(sc->dev, "  %-26s @ %#09jx = %#010x\n", name,
		    (uintmax_t)byte, v);
}

/* Engine state: what the platform left running, or what the PSP started. */
static void
rdna2_report_state(struct rdna2_softc *sc, const char *when)
{
	struct rdna2_ip_info *ip = &sc->ip;

	device_printf(sc->dev, "%s state:\n", when);
	rdna2_report(sc, "PSP C2PMSG_64 (ring)", &ip->mp0, 0, MP0_C2PMSG_64);
	rdna2_report(sc, "PSP C2PMSG_81 (sOS alive)", &ip->mp0, 0,
	    MP0_C2PMSG_81);
	if (ip->mp1.major == 13 && ip->mp1.minor == 0 && ip->mp1.rev == 5) {
		rdna2_report(sc, "SMU C2PMSG_33 (resp)", &ip->mp1, 0,
		    MP1_1305_C2PMSG_33);
	} else {
		device_printf(sc->dev, "  SMU %u.%u.%u: mailbox not known\n",
		    ip->mp1.major, ip->mp1.minor, ip->mp1.rev);
	}
	if (ip->mmhub.major == 2 && (ip->mmhub.minor == 3 ||
	    ip->mmhub.minor == 4)) {
		rdna2_report(sc, "MMHUB FB_LOCATION_BASE", &ip->mmhub, 1,
		    MMHUB23_FB_LOCATION_BASE);
		rdna2_report(sc, "MMHUB FB_LOCATION_TOP", &ip->mmhub, 1,
		    MMHUB23_FB_LOCATION_TOP);
	}
	rdna2_report(sc, "GC GB_ADDR_CONFIG", &ip->gc, 0, GC103_GB_ADDR_CONFIG);
	rdna2_report(sc, "GC CP_ME_CNTL", &ip->gc, 0, GC103_CP_ME_CNTL);
	rdna2_report(sc, "GC CP_MEC_CNTL", &ip->gc, 0, GC103_CP_MEC_CNTL);
	rdna2_report(sc, "GC RLC_CNTL", &ip->gc, 1, GC103_RLC_CNTL);
	rdna2_report(sc, "GC CP_STAT", &ip->gc, 0, GC103_CP_STAT);
	rdna2_report(sc, "GC RLC_RLCS_BOOTLOAD_STATUS", &ip->gc, 1,
	    GC103_RLC_BOOTLOAD_STATUS);
}

/*
 * kenv hw.atrium_rdna2.power=N: N metrics samples, 1 s apart (idle power,
 * measuring whether GC can idle; read-only).
 */
static void
power_samples(struct rdna2_softc *sc, const char *label)
{
	int n = 0, i;

	TUNABLE_INT_FETCH("hw.atrium_rdna2.power", &n);
	for (i = 0; i < MIN(n, 30); i++) {
		if (i != 0)
			pause("rdna2pw", hz);
		if (rdna2_smu_metrics(sc, label) != 0)
			break;
	}
}

/*
 * Copy queues are offered where a copy engine earns its place: a GPU with
 * VRAM of its own, where uploads cross PCIe. GC 10.3.1, .3, .6 and .7 are
 * the APUs (Van Gogh, Yellow Carp, Raphael, Mendocino; amdgpu flags them
 * AMD_IS_APU by PCI ID), which share system memory, so a shader copies as
 * well. kenv hw.atrium_rdna2.copy=1 offers them anyway (to check them on
 * an APU); copy=0 never.
 */
static void
copy_detect(struct rdna2_softc *sc)
{
	int copy = -1;
	u_int rev = sc->ip.gc.rev;
	bool apu = rev == 1 || rev == 3 || rev == 6 || rev == 7;

	TUNABLE_INT_FETCH("hw.atrium_rdna2.copy", &copy);
	sc->copy_on = copy == -1 ? !apu : copy != 0;
	device_printf(sc->dev, "fe: copy queues %s (gfx10.3.%u, %s%s)\n",
	    sc->copy_on ? "offered" : "not offered", rev,
	    apu ? "an APU" : "dedicated VRAM",
	    copy == -1 ? "" : ", set by hw.atrium_rdna2.copy");
}

/*
 * sysctl aperture_canary (root): write v, every word of the aperture
 * probe's two carve-out pages is v (0: zeros again); canary_mc0/1 name
 * them and ap_lo/ap_hi read the GC hub's system aperture back.
 */
static int
aperture_canary_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v = 0;
	int err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if (!sc->gmc_on)
		return (ENXIO);
	rdna2_gmc_aperture(sc, &sc->ap_lo, &sc->ap_hi);
	return (rdna2_gmc_canary(sc, v, sc->canary_mc));
}

/*
 * sysctl dummy_plant (root, and only with inject RDNA2_INJECT_DUMMY_PLANT
 * set at attach, else EPERM): write v (non-zero) to the first and last word
 * of the hubs' fault-default page, as a faulting write would: the positive
 * control of the check at every handover (clean_dummy_check), which must
 * count it in dummy_dirty, log it and zero the page.
 */
static int
dummy_plant_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	volatile uint32_t *d;
	u_int v = 0;
	int err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((sc->inject & RDNA2_INJECT_DUMMY_PLANT) == 0)
		return (EPERM);
	if (v == 0)
		return (EINVAL);
	if ((d = sc->dummy) == NULL)
		return (ENXIO);
	d[0] = v;
	d[PAGE_SIZE / 4 - 1] = v;
	wmb();
	device_printf(sc->dev, "dummy page: %#x planted (sysctl dummy_plant)\n",
	    v);
	return (0);
}

/*
 * sysctl ctx_end_bad: the live client VMIDs whose context end on either
 * hub (GC, or MMHUB, which copy queues go through) is not the one they
 * were made with (after a reset, too); a negative
 * when none is live, so "0" always means some were checked.
 */
static int
ctx_end_bad_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	int bad = 0, live = 0;
	u_int v;

	sx_xlock(&sc->vm_sx);
	for (v = 1; v < 16; v++) {
		if ((sc->vmids_used & (1u << v)) == 0)
			continue;
		live++;
		uint64_t eg = rdna2_hub_ctx_end(sc, true, v);
		uint64_t em = rdna2_hub_ctx_end(sc, false, v);

		if (eg != sc->vmid_last[v] || em != sc->vmid_last[v]) {
			device_printf(sc->dev, "vm: VMID %u ends at %#jx (GC), "
			    "%#jx (MMHUB), made with %#jx\n", v, (uintmax_t)eg,
			    (uintmax_t)em, (uintmax_t)sc->vmid_last[v]);
			bad++;
		}
	}
	sx_xunlock(&sc->vm_sx);
	if (live == 0)
		bad = -1;
	return (sysctl_handle_int(oidp, &bad, 0, req));
}

/* sysctl dev.atrium_gpu_amd_rdna2.N.power_sample: write 1, one sample. */
static int
power_sample_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	int v = 0, err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL || v == 0)
		return (err);
	return (rdna2_smu_metrics(sc, "sysctl"));
}

/*
 * sysctl dev.atrium_gpu_amd_rdna2.N.recover: write 1, and the client
 * node's service task resets GFX under the open clients (rdna2_recover.c).
 */
#ifdef RDNA2_SELFTEST
/* gl2_selftest: write 1 to run rdna2_gl2test.c (root; client node on). */
static int
gl2_selftest_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	int v = 0, err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL || v == 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	return (rdna2_gl2_selftest(sc));
}
#endif

/*
 * A device-wide counter only root on the host may read: one app could
 * otherwise watch another's faults, charges or handovers through it
 * (a plain CTLFLAG_RD sysctl is readable by every user and in every
 * jail). priv_check(PRIV_DRIVER) refuses jailed root too.
 */
static int
priv_uint_sysctl(SYSCTL_HANDLER_ARGS)
{
	u_int v;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	v = *(volatile u_int *)arg1;
	return (sysctl_handle_int(oidp, &v, 0, req));
}

/* CP_ME_CNTL as it reads now. Root. */
static int
me_cntl_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	rdna2_gfx_get(sc);
	v = rdna2_me_cntl(sc);
	rdna2_gfx_put(sc);
	return (sysctl_handle_int(oidp, &v, 0, req));
}

/* RLC_PG_CNTL as it reads now: bit 0 set, the RLC may gate GFX. Root. */
static int
pg_cntl_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	rdna2_gfx_get(sc);
	v = rdna2_pg_cntl(sc);
	rdna2_gfx_put(sc);
	return (sysctl_handle_int(oidp, &v, 0, req));
}

/* The same for a flag, read as SYSCTL_ADD_BOOL gives it. */
static int
priv_bool_sysctl(SYSCTL_HANDLER_ARGS)
{
	bool v;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	v = *(volatile bool *)arg1;
	return (sysctl_handle_bool(oidp, &v, 0, req));
}

static int
rdna2_lease_sysctl(struct rdna2_softc *sc, int *lease_set, uid_t *lease_uid,
    char *lease_jail, size_t jail_sz, const char *label,
    struct sysctl_oid *oidp, struct sysctl_req *req)
{
	char buf[MAXHOSTNAMELEN + 16];
	char *colon, *end;
	u_long uid;
	int err;

	if (req->newptr != NULL &&
	    (err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);

	mtx_lock(&sc->hq_mtx);
	if (*lease_set)
		snprintf(buf, sizeof(buf), "%s:%u", lease_jail,
		    (unsigned)*lease_uid);
	else
		buf[0] = '\0';
	mtx_unlock(&sc->hq_mtx);

	err = sysctl_handle_string(oidp, buf, sizeof(buf), req);
	if (err != 0 || req->newptr == NULL)
		return (err);

	if (buf[0] == '\0') {
		mtx_lock(&sc->hq_mtx);
		*lease_set = 0;
		lease_jail[0] = '\0';
		*lease_uid = 0;
		mtx_unlock(&sc->hq_mtx);
		device_printf(sc->dev, "%s cleared (host only)\n", label);
		return (0);
	}
	colon = strrchr(buf, ':');
	if (colon == NULL || colon == buf ||
	    (size_t)(colon - buf) >= jail_sz)
		return (EINVAL);
	*colon = '\0';
	uid = strtoul(colon + 1, &end, 10);
	if (end == colon + 1 || *end != '\0' || uid > UID_MAX)
		return (EINVAL);

	mtx_lock(&sc->hq_mtx);
	strlcpy(lease_jail, buf, jail_sz);
	*lease_uid = (uid_t)uid;
	*lease_set = 1;
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "%s leased to jail %s uid %lu\n",
	    label, buf, uid);
	return (0);
}

static int
rdna2_broker_lease_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;

	return (rdna2_lease_sysctl(sc, &sc->broker_lease_set,
	    &sc->broker_lease_uid, sc->broker_lease_jail,
	    sizeof(sc->broker_lease_jail), "broker_lease", oidp, req));
}

static int
rdna2_compositor_lease_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;

	return (rdna2_lease_sysctl(sc, &sc->compositor_lease_set,
	    &sc->compositor_lease_uid, sc->compositor_lease_jail,
	    sizeof(sc->compositor_lease_jail), "compositor_lease", oidp, req));
}

static int
recover_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	int v = 0, err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL || v == 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	atomic_store_rel_int(&sc->recover_req, 1);
	rdna2_fe_kick(sc, 0);
	return (0);
}

/* What each VMID may reach, read back: struct rdna2_vmid_regs[16]. Root. */
static int
vmid_regs_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	struct rdna2_vmid_regs *r;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	r = malloc(16 * sizeof(*r), M_TEMP, M_WAITOK | M_ZERO);
	rdna2_gfx_get(sc);
	rdna2_vmid_regs(sc, r);
	rdna2_gfx_put(sc);
	err = SYSCTL_OUT(req, r, 16 * sizeof(*r));
	free(r, M_TEMP);
	return (err);
}

/*
 * sysctl gds_open (root, and only with inject RDNA2_INJECT_GDS_OPEN set at
 * attach, else EPERM): write a mask of VMIDs, and each reaches all of GDS.
 * The control of si_leftover gds: then a leak must show.
 */
static int
gds_open_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v = 0;
	int err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((sc->inject & RDNA2_INJECT_GDS_OPEN) == 0)
		return (EPERM);
	if ((v & ~0xfffeu) != 0)
		return (EINVAL);
	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	rdna2_gfx_get(sc);
	rdna2_gds_open(sc, v);
	rdna2_gfx_put(sc);
	device_printf(sc->dev, "gds: opened to VMIDs %#x (sysctl gds_open)\n",
	    v);
	return (0);
}

/* The last turns, for the tests: struct rdna2_turn_ent, oldest first. Root. */
static int
turn_log_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	struct rdna2_turn_ent *v;
	u_int n;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	v = malloc(RDNA2_TURN_LOG * sizeof(*v), M_TEMP, M_WAITOK | M_ZERO);
	n = rdna2_turn_log(sc, v);
	err = SYSCTL_OUT(req, v, n * sizeof(*v));
	free(v, M_TEMP);
	return (err);
}

/*
 * priv_canary: SDMA0_PUB_DUMMY_REG0, a dummy register outside every range a
 * client IB may write. Read it; root may write it, to show a landed write
 * would be seen. The client-privilege check (si_privreg) has an IB write it
 * and reads it back here: the value must not change.
 */
#define PRIV_CANARY	0x0051		/* GC segment 0 */

static int
priv_canary_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v;
	int err;

	if (!sc->fe_on || sc->gpu_dead)
		return (ENXIO);
	rdna2_gfx_get(sc);
	v = gc_r(sc, PRIV_CANARY);
	rdna2_gfx_put(sc);
	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	rdna2_gfx_get(sc);
	gc_w(sc, PRIV_CANARY, v);
	rdna2_gfx_put(sc);
	return (0);
}

/* flush_fail (root): 1, the next flush of a client's VMID times out. */
static int
flush_fail_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v = 0;
	int err;

	err = sysctl_handle_int(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (v != 1)
		return (EINVAL);
	atomic_set_int(&sc->inject, RDNA2_INJECT_HUB_WEDGE);
	return (0);
}

static int
priv_canary_reg_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v = sc->ip.gc.base[0] + PRIV_CANARY;	/* absolute dword */

	return (sysctl_handle_int(oidp, &v, 0, req));
}

/*
 * gds_word: GDS's first word, read and written by a kernel job (root).
 * gds_word_reg: the same by the kernel's own register access, as a client's IB
 * may try it. For si_leftover gdsreg: do the registers reach GDS, and is the
 * word zero after a handover?
 */
static int
gds_word_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	uint32_t v = 0;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead || sc->ip.gc.nbase < 2)
		return (ENXIO);
	sx_slock(&sc->reset_sx);
	rdna2_gfx_get(sc);
	err = sc->gpu_dead ? ENXIO : rdna2_gds_word(sc, &v, false);
	rdna2_gfx_put(sc);
	sx_sunlock(&sc->reset_sx);
	if (err != 0)
		return (err);
	err = sysctl_handle_32(oidp, &v, 0, req);
	if (err != 0 || req->newptr == NULL)
		return (err);
	sx_slock(&sc->reset_sx);
	rdna2_gfx_get(sc);
	err = sc->gpu_dead ? ENXIO : rdna2_gds_word(sc, &v, true);
	rdna2_gfx_put(sc);
	sx_sunlock(&sc->reset_sx);
	return (err);
}

static int
gds_word_reg_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct rdna2_softc *sc = arg1;
	u_int v;
	int err;

	if ((err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);
	if (!sc->fe_on || sc->gpu_dead || sc->ip.gc.nbase < 2)
		return (ENXIO);
	rdna2_gfx_get(sc);
	mtx_lock(&sc->hq_mtx);
	gc1_w(sc, GDS_RD_ADDR, 0);
	v = gc1_r(sc, GDS_RD_DATA);
	mtx_unlock(&sc->hq_mtx);
	rdna2_gfx_put(sc);
	return (sysctl_handle_int(oidp, &v, 0, req));
}

static int
rdna2_detach(device_t dev)
{
	struct rdna2_softc *sc = device_get_softc(dev);
	bool loaded;

	/* Clients still hold VMs, BOs or queues: keep the device. */
	if (rdna2_fe_stop(sc) != 0) {
		device_printf(dev, "fe: client objects still open; detach "
		    "refused\n");
		return (EBUSY);
	}
	/* The reset clears gfx_loaded, so what was up is noted here. */
	loaded = sc->regs != NULL && sc->gfx_loaded;
	if (loaded && rdna2_gfxoff_forbid(sc, "detach") == 0 &&
	    rdna2_rlc_running(sc))
		(void)rdna2_pg_off(sc, "detach");
	if (sc->regs != NULL)
		rdna2_sdma_stop(sc);
	if (sc->regs != NULL)
		rdna2_gq_stop(sc);
	if (sc->regs != NULL)
		rdna2_cp_stop(sc);
	if (sc->regs != NULL)
		rdna2_gmc_stop(sc);
	rdna2_cp_free(sc);
	rdna2_gq_free(sc);
	rdna2_clean_free(sc);
	rdna2_sdma_free(sc);
	if (sc->regs != NULL)
		rdna2_psp_stop(sc);
	/* Leave GFX as the platform had it, so bring-up can run again. */
	if (sc->regs != NULL && sc->gfx_loaded)
		(void)rdna2_gfx_reset(sc, "detach");
	if (sc->doorbell != NULL)
		bus_release_resource(dev, SYS_RES_MEMORY, sc->doorbell_rid,
		    sc->doorbell);
	sc->doorbell = NULL;
	if (sc->regs != NULL)
		bus_release_resource(dev, SYS_RES_MEMORY, sc->regs_rid,
		    sc->regs);
	sc->regs = NULL;
	if (mtx_initialized(&sc->ind_mtx))
		mtx_destroy(&sc->ind_mtx);
	if (mtx_initialized(&sc->ih_mtx))
		mtx_destroy(&sc->ih_mtx);
	if (mtx_initialized(&sc->hq_mtx))
		mtx_destroy(&sc->hq_mtx);
	if (mtx_initialized(&sc->inv_mtx))
		mtx_destroy(&sc->inv_mtx);
	if (mtx_initialized(&sc->sdma_mtx))
		mtx_destroy(&sc->sdma_mtx);
	if (mtx_initialized(&sc->gl2_mtx))
		mtx_destroy(&sc->gl2_mtx);
	if (lock_initialized(&sc->kiq_sx.lock_object))
		sx_destroy(&sc->kiq_sx);
	if (lock_initialized(&sc->gds_sx.lock_object))
		sx_destroy(&sc->gds_sx);
	if (lock_initialized(&sc->smu_sx.lock_object))
		sx_destroy(&sc->smu_sx);
	return (0);
}

/* The guest goes down with us attached: GFXOFF must not stay allowed. */
static int
rdna2_shutdown(device_t dev)
{
	/* A hold that is never put back, so no allow follows. */
	rdna2_gfx_get(device_get_softc(dev));
	return (0);
}

static int
rdna2_attach(device_t dev)
{
	struct rdna2_softc *sc = device_get_softc(dev);

	sc->dev = dev;
	sc->gfx_off = true;		/* until the SMU says otherwise */
	mtx_init(&sc->ind_mtx, "rdna2 indirect", NULL, MTX_DEF);
	mtx_init(&sc->ih_mtx, "rdna2 ih", NULL, MTX_DEF);
	mtx_init(&sc->hq_mtx, "rdna2 hq", NULL, MTX_DEF);
	mtx_init(&sc->inv_mtx, "rdna2 inv", NULL, MTX_DEF);
	mtx_init(&sc->sdma_mtx, "rdna2 sdma", NULL, MTX_DEF);
	mtx_init(&sc->gl2_mtx, "rdna2 gl2", NULL, MTX_DEF);
	sx_init(&sc->kiq_sx, "rdna2 kiq");
	sx_init(&sc->gds_sx, "rdna2 gds");
	sx_init(&sc->smu_sx, "rdna2 smu");
	TUNABLE_INT_FETCH("hw.atrium_rdna2.inject", &sc->inject);
	sc->regs_rid = PCIR_BAR(5);
	sc->regs = bus_alloc_resource_any(dev, SYS_RES_MEMORY, &sc->regs_rid,
	    RF_ACTIVE);
	if (sc->regs == NULL) {
		device_printf(dev, "failed to map BAR5\n");
		rdna2_detach(dev);
		return (ENXIO);
	}
	/*
	 * BAR2: the doorbells. kenv hw.atrium_rdna2.doorbell=0 leaves them
	 * off (the MEC polls write pointers instead, rdna2_hq.c).
	 */
	{
		int db = 1;

		TUNABLE_INT_FETCH("hw.atrium_rdna2.doorbell", &db);
		sc->doorbell_rid = PCIR_BAR(2);
		if (db)
			sc->doorbell = bus_alloc_resource_any(dev,
			    SYS_RES_MEMORY, &sc->doorbell_rid, RF_ACTIVE);
		if (db && sc->doorbell == NULL)
			device_printf(dev, "no doorbell BAR; queues poll\n");
	}
	/* Probe saw GC 10.3; the softc gets its own copy of the table. */
	if (rdna2_read_discovery(sc->regs, &sc->ip, &sc->vram_mib,
	    &sc->gcinfo, &sc->gcinfo_ok) != 0 ||
	    !rdna2_gc_is_ours(&sc->ip)) {
		device_printf(dev, "IP discovery changed since probe\n");
		rdna2_detach(dev);
		return (ENXIO);
	}
	device_printf(dev, "%u MiB VRAM carve-out, %u IP instances\n",
	    sc->vram_mib, sc->ip.nips);
	rdna2_ip_print(sc, "GC", &sc->ip.gc);
	if (sc->gcinfo_ok)
		device_printf(dev, "GC table 1.%u: %u SE, %u SA a SE, %u+%u WGP "
		    "a SA, %u VGPRs a lane, %u waves a SIMD, %u KiB LDS a CU\n",
		    sc->gcinfo.version_minor, sc->gcinfo.num_se,
		    sc->gcinfo.num_sa_per_se, sc->gcinfo.num_wgp0_per_sa,
		    sc->gcinfo.num_wgp1_per_sa, sc->gcinfo.num_gprs,
		    sc->gcinfo.max_waves_per_simd, sc->gcinfo.lds_size_kib);
	else
		device_printf(dev, "no GC table: the cleaner will refuse\n");
	rdna2_ip_print(sc, "PSP", &sc->ip.mp0);
	rdna2_ip_print(sc, "SMU", &sc->ip.mp1);
	rdna2_ip_print(sc, "SMUIO", &sc->ip.smuio);
	rdna2_ip_print(sc, "SDMA", &sc->ip.sdma0);
	rdna2_ip_print(sc, "MMHUB", &sc->ip.mmhub);
	rdna2_ip_print(sc, "OSSSYS", &sc->ip.osssys);
	rdna2_ip_print(sc, "NBIF", &sc->ip.nbif);
	rdna2_ip_print(sc, "DCN", &sc->ip.dmu);
	rdna2_indirect_init(sc);
	device_printf(dev, "indirect pair %s\n",
	    sc->indirect_ok ? "self-checked" : "not available");
	/*
	 * Before any GC register: an earlier run may have left GFX down. Not
	 * after a detach: it disallowed GFXOFF, then reset GFX, and the SMU
	 * did not answer DisallowGfxOff sent 2 ms after such a reset, and its
	 * mailbox stayed busy (2026-12-30).
	 */
	if (rdna2_psp_ring_gone(sc)) {
		device_printf(dev, "gfxoff: attach: the last driver detached; "
		    "GFX is as its reset left it\n");
		sc->gfx_off = false;
	} else if (rdna2_gfxoff_forbid(sc, "attach") != 0) {
		rdna2_detach(dev);
		return (ENXIO);
	}
	rdna2_report_state(sc, "pre-driver");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "power_sample", CTLTYPE_INT | CTLFLAG_WR | CTLFLAG_MPSAFE, sc, 0,
	    power_sample_sysctl, "I", "write 1: one SMU metrics sample");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "dummy_plant", CTLTYPE_UINT | CTLFLAG_WR | CTLFLAG_MPSAFE, sc,
	    0, dummy_plant_sysctl, "IU",
	    "write a word to the fault-default page (the handover check's "
	    "positive control)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "aperture_canary", CTLTYPE_UINT | CTLFLAG_WR | CTLFLAG_MPSAFE, sc,
	    0, aperture_canary_sysctl, "IU",
	    "write v: the aperture probe's two carve-out pages are v (0: zero)");
	SYSCTL_ADD_U64(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "canary_mc0", CTLFLAG_RD, &sc->canary_mc[0], 0,
	    "MC address of the system aperture's default page (a canary)");
	SYSCTL_ADD_U64(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "canary_mc1", CTLFLAG_RD, &sc->canary_mc[1], 0,
	    "MC address of the page after it (a canary)");
	SYSCTL_ADD_U64(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "ap_lo", CTLFLAG_RD, &sc->ap_lo, 0,
	    "the GC hub's system aperture, low MC byte (read back)");
	SYSCTL_ADD_U64(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "ap_hi", CTLFLAG_RD, &sc->ap_hi, 0,
	    "the GC hub's system aperture, high MC byte (read back)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "ctx_end_bad", CTLTYPE_INT | CTLFLAG_RD | CTLFLAG_MPSAFE, sc, 0,
	    ctx_end_bad_sysctl, "I",
	    "live client VMIDs whose context end is not as made (-1: none live)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "vmid_regs", CTLTYPE_OPAQUE | CTLFLAG_RD | CTLFLAG_MPSAFE, sc, 0,
	    vmid_regs_sysctl, "S,rdna2_vmid_regs",
	    "what each VMID may reach of GDS, GWS and OA, and its shader setup");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gds_open", CTLTYPE_UINT | CTLFLAG_WR | CTLFLAG_MPSAFE, sc, 0,
	    gds_open_sysctl, "IU",
	    "write a VMID mask: GDS opened to them (inject 0x2000 only)");
	SYSCTL_ADD_U64(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "fb_mc", CTLFLAG_RD, &sc->fb_mc, 0,
	    "MC address of carve-out byte 0");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "recover", CTLTYPE_INT | CTLFLAG_WR | CTLFLAG_MPSAFE, sc, 0,
	    recover_sysctl, "I", "write 1: reset GFX under the open clients");
#ifdef RDNA2_SELFTEST
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gl2_selftest", CTLTYPE_INT | CTLFLAG_WR | CTLFLAG_MPSAFE, sc, 0,
	    gl2_selftest_sysctl, "I", "write 1: move a written page between "
	    "two VMs and count what GL2 kept (EIO: something was)");
#endif
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gfx_refused", CTLFLAG_RD, __DEVOLATILE(u_int *, &sc->gfx_refused),
	    0, "GC register accesses refused: GFX may have been powered down");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gfxoff_allows", CTLFLAG_RD, &sc->gfxoff_allows, 0,
	    "times GFXOFF was allowed");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gfxoff_allow_skips", CTLFLAG_RD, &sc->gfxoff_allow_skips, 0,
	    "times it was not, with a GPU reset owed (asked again each second)");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gfxoff_wakes", CTLFLAG_RD, &sc->gfxoff_wakes, 0,
	    "times GFX was held on again after GFXOFF was allowed");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "vmids_dead", CTLFLAG_RD, &sc->vmids_dead, 0,
	    "VMIDs kept until a GPU reset: their last flush failed");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "cq_parked", CTLFLAG_RD, &sc->cq_nparked, 0,
	    "copy queues' windows kept until a GPU reset");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "allow_pings", CTLFLAG_RD, &sc->allow_pings, 0,
	    "times the KIQ answered before GFXOFF was allowed");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "allow_ping_fails", CTLFLAG_RD, &sc->allow_ping_fails, 0,
	    "times it did not: a GPU reset was owed instead");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gfxoff_ms", CTLFLAG_RD, &sc->gfxoff_ms, 0,
	    "ms GFXOFF was allowed, up to the last wake (not proof it was off)");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "off_waits", CTLFLAG_RD, &sc->off_waits, 0,
	    "wakes that came so soon after an allow that they waited");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "dis_last_us", CTLFLAG_RD, &sc->dis_last_us, 0,
	    "us the SMU took to answer the last wake's DisallowGfxOff");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "ping_last_us", CTLFLAG_RD, &sc->ping_last_us, 0,
	    "us the KIQ took to answer the last wake's ping");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clear_last_us", CTLFLAG_RD, &sc->clear_last_us, 0,
	    "us from the SMU's OK to RLC power gating off, the last wake");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "stat_before", CTLFLAG_RD, &sc->stat_before, 0,
	    "RLC_GPM_STAT before the last wake turned RLC power gating off");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "stat_after", CTLFLAG_RD, &sc->stat_after, 0,
	    "RLC_GPM_STAT after it");
	SYSCTL_ADD_INT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "wake_gap_us", CTLFLAG_RW, &sc->wake_gap_us, 0,
	    "test: a wake waits this long before that (us)");
	SYSCTL_ADD_INT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "smu_poll_us", CTLFLAG_RW, &sc->smu_poll_us, 0,
	    "test: poll the SMU this finely for 2 ms (0: each ms)");
	SYSCTL_ADD_INT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "allow_ms", CTLFLAG_RW, &sc->allow_ms, 0,
	    "test: GFXOFF this long after the last use (0: 100 ms)");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "off_last_us", CTLFLAG_RD, &sc->off_last_us, 0,
	    "us from power gating armed for an allow to the last wake");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "allow_ping_skips", CTLFLAG_RD, &sc->allow_ping_skips, 0,
	    "times it could not be asked (tried again each second)");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "pg_ons", CTLFLAG_RD, &sc->pg_ons, 0,
	    "times RLC power gating was set before GFXOFF was allowed");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "pg_offs", CTLFLAG_RD, &sc->pg_offs, 0,
	    "times RLC power gating was cleared after a wake");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "pings", CTLFLAG_RD, &sc->pings, 0,
	    "wakes after which the KIQ answered");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "ping_max_us", CTLFLAG_RD, &sc->ping_max_us, 0,
	    "the slowest of those answers, us");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hq_maps", CTLFLAG_RD, &sc->hq_maps, 0,
	    "compute queues mapped by the KIQ");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hq_map_us", CTLFLAG_RD, &sc->hq_map_us, 0,
	    "the slowest map, us");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hq_unmaps", CTLFLAG_RD, &sc->hq_unmaps, 0,
	    "compute queues unmapped by the KIQ");
	SYSCTL_ADD_UINT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hq_unmap_us", CTLFLAG_RD, &sc->hq_unmap_us, 0,
	    "the slowest unmap, us");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "broker_lease", CTLTYPE_STRING | CTLFLAG_RW | CTLFLAG_MPSAFE,
	    sc, 0, rdna2_broker_lease_sysctl, "A",
	    "GPU broker control-node lease (<jail>:<uid>, host-only)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "compositor_lease", CTLTYPE_STRING | CTLFLAG_RW | CTLFLAG_MPSAFE,
	    sc, 0, rdna2_compositor_lease_sysctl, "A",
	    "GPU compositor CRITICAL-priority lease (<jail>:<uid>, host-only)");
	{
		int share = 0;

		int excl = 1;

		TUNABLE_INT_FETCH("hw.atrium_rdna2.gfx_share", &share);
		sc->gq_share = share != 0;
		TUNABLE_INT_FETCH("hw.atrium_rdna2.excl", &excl);
		sc->excl = excl != 0;
	}
	{
		int on = 0, ms = 250, comp = 100;

		/* Owners take turns (rdna2_turn.c). At attach only. */
		TUNABLE_INT_FETCH("hw.atrium_rdna2.turns", &on);
		TUNABLE_INT_FETCH("hw.atrium_rdna2.turn_ms", &ms);
		TUNABLE_INT_FETCH("hw.atrium_rdna2.turn_comp_ms", &comp);
		TUNABLE_INT_FETCH("hw.atrium_rdna2.turns_test", &sc->turn_test);
		sc->turns = on != 0;
		/* Zero GDS at each handover too. Off until it has run. */
		on = 0;
		TUNABLE_INT_FETCH("hw.atrium_rdna2.clean_gds", &on);
		sc->clean_gds = on != 0;
		if (sc->turn_test != 0)
			device_printf(dev, "turns_test %#x: TEST BEHAVIOUR\n",
			    sc->turn_test);
		sc->turn_ms = MIN(MAX(ms, 10), 4000);
		sc->turn_comp_ms = MIN(MAX(comp, 10), 4000);
	}
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_log", CTLTYPE_OPAQUE | CTLFLAG_RD | CTLFLAG_MPSAFE, sc, 0,
	    turn_log_sysctl, "S,rdna2_turn_ent",
	    "turns: the last 256 jobs written: number, account, queue, seq");
	SYSCTL_ADD_BOOL(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turns", CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->turns, 0,
	    "1: every owner may hold shader queues and their work takes turns "
	    "(off by default; kenv hw.atrium_rdna2.turns at attach only)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_handovers", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->turn_handovers, 0, priv_uint_sysctl, "IU",
	    "turns: the cores cleaned for another owner's turn");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_us_last", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->turn_us_last, 0, priv_uint_sysctl, "IU",
	    "turns: the last handover's clean, dummy-page check included, in microseconds");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_us_max", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->turn_us_max, 0, priv_uint_sysctl, "IU",
	    "turns: the longest");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_overruns", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->turn_overruns, 0, priv_uint_sysctl, "IU",
	    "turns: queues killed past the limit with others waiting");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "switches", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->switches, 0, priv_uint_sysctl, "IU",
	    "graphics state cleared on the shared ring for another owner");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "switch_hangs", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->switch_hangs, 0, priv_uint_sysctl, "IU",
	    "of those, how many hung (the client before is charged the reset)");
	SYSCTL_ADD_BOOL(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_gds", CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->clean_gds, 0,
	    "1: a handover zeroes GDS (kenv hw.atrium_rdna2.clean_gds)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gds_zero_failed", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->gds_zero_failed, 0, priv_uint_sysctl, "IU",
	    "jobs that should have zeroed GDS (attach, recovery) and failed");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gds_word", CTLTYPE_UINT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc, 0,
	    gds_word_sysctl, "IU", "GDS's first word (root; for the tests)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gds_word_reg", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, sc, 0,
	    gds_word_reg_sysctl, "IU", "the same by GDS_RD_DATA (root)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "me_cntl", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, sc, 0,
	    me_cntl_sysctl, "IU",
	    "CP_ME_CNTL: bit 24 set, the constant engine is halted");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "pg_cntl", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, sc, 0,
	    pg_cntl_sysctl, "IU",
	    "RLC_PG_CNTL: bit 0 set, the RLC may power-gate GFX (root)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_overlap", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->turn_overlap, 0, priv_uint_sysctl, "IU",
	    "turns: jobs written with another owner's on the hardware (never)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "turn_foreign", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->turn_foreign, 0, priv_uint_sysctl, "IU",
	    "turns: kills with another owner's work on the hardware (never)");
	SYSCTL_ADD_BOOL(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "excl", CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->excl, 0,
	    "1 (the default; kenv hw.atrium_rdna2.excl at attach): one owner's "
	    "shader queues at a time, the cleaner between owners; 0 lets owners "
	    "share, and leftovers may cross");
	sc->slot_check = RDNA2_SLOT_CHECK_NONE;
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "slot_check", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->slot_check, 0,
	    priv_uint_sysctl, "IU",
	    "attach: 0 every compute slot took a queue, 255 not checked, else "
	    "the first slot that failed (no client node)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_faults", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_faults, 0,
	    priv_uint_sysctl, "IU",
	    "cleans that failed since attach (driver faults)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_owed", CTLTYPE_U8 | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_owed, 0,
	    priv_bool_sysctl, "CU",
	    "a clean failed and none has landed since: the cores are not "
	    "known clean");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_reset", CTLTYPE_U8 | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_reset, 0,
	    priv_bool_sysctl, "CU",
	    "a failed clean's GPU reset is not done: no handover");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_ms_max", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_ms_max, 0,
	    priv_uint_sysctl, "IU",
	    "the slowest clean that landed, in ms (it is given CLEAN_MS)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_us_max", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_us_max, 0,
	    priv_uint_sysctl, "IU",
	    "the slowest clean that landed, in microseconds");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_us_last", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_us_last, 0,
	    priv_uint_sysctl, "IU",
	    "the last clean that landed, in microseconds");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hq_wait_timeouts", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->hq_wait_timeouts, 0,
	    priv_uint_sysctl, "IU",
	    "queue waits that slept to their 10 ms timeout, not woken by the fence");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "clean_wait_timeouts", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->clean_wait_timeouts, 0,
	    priv_uint_sysctl, "IU",
	    "of those, the ones in the last clean that landed");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "ih_faults", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->ih_faults, 0,
	    priv_uint_sysctl, "IU", "UTCL2 page-fault entries the IH has seen");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "dummy_dirty", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->dummy_dirty, 0,
	    priv_uint_sysctl, "IU", "handovers that found the fault-default page written (zeroed)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "excl_n", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->excl_n, 0,
	    priv_uint_sysctl, "IU",
	    "live client shader queues of the owner holding the device");
	/* Read-only: kenv hw.atrium_rdna2.gfx_share at attach, until tested. */
	SYSCTL_ADD_BOOL(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gfx_share", CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->gq_share, 0,
	    "1: client graphics queues share one kernel ring (off by default; "
	    "kenv hw.atrium_rdna2.gfx_share at attach only, untested)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "priv_canary", CTLTYPE_UINT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc, 0,
	    priv_canary_sysctl, "IU", "a dummy register no client IB may "
	    "write (root may)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "flush_fail", CTLTYPE_UINT | CTLFLAG_RW | CTLFLAG_MPSAFE, sc, 0,
	    flush_fail_sysctl, "IU", "test: 1, the next client TLB flush times "
	    "out, and a GPU reset follows");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "priv_canary_reg", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, sc,
	    0, priv_canary_reg_sysctl, "IU", "its absolute dword offset");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gpu_resets", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->gpu_resets, 0,
	    priv_uint_sysctl, "IU",
	    "GFX resets under open clients");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hq_dead_check", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->dead_check, 0,
	    priv_uint_sysctl, "IU",
	    "what the hq self-test read of dead work (RDNA2_DEADCK_*)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "hang_kills", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->hang_kills, 0,
	    priv_uint_sysctl, "IU",
	    "events in which hung client queues were killed (rdna2_kill_note)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "fault_left", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->fault_left, 0,
	    priv_uint_sysctl, "IU",
	    "a queue's own GFX hub faults still latched after its reset");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "fault_other", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->fault_other, 0,
	    priv_uint_sysctl, "IU",
	    "another VMID's faults found latched there, left to be handled");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "kill_charges", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->kill_charges, 0,
	    priv_uint_sysctl, "IU",
	    "of those, charged to an account");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "reset_charges", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->reset_charges, 0,
	    priv_uint_sysctl, "IU",
	    "accounts charged a GPU reset");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "spared_jobs", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->spared_jobs, 0,
	    priv_uint_sysctl, "IU",
	    "jobs failed ECANCELED: lost to a reset their account did not owe");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "charge_uid", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->charge_uid, 0,
	    priv_uint_sysctl, "IU",
	    "the uid the last charge (reset or kill) went to");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gq_close", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->gq_close, 0,
	    priv_uint_sysctl, "IU",
	    "how the last graphics queue close with a wave kill went (RDNA2_GQCLOSE_*)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "copy_charges", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->copy_charges, 0,
	    priv_uint_sysctl, "IU", "copy-engine resets charged to an app");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "copy_charge_uid", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->copy_charge_uid, 0,
	    priv_uint_sysctl, "IU", "the uid the last of them was charged to");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "copy_uncharged", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE, &sc->copy_uncharged, 0,
	    priv_uint_sysctl, "IU", "copy-engine resets at a close, charged to nobody (cap reached "
	    "while the engine moved)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "cleans", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->cleans, 0,
	    priv_uint_sysctl, "IU",
	    "cleaner runs that landed (rdna2_clean.c)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gpu_resets_ok", CTLTYPE_UINT | CTLFLAG_RD | CTLFLAG_MPSAFE,
	    &sc->gpu_resets_ok, 0,
	    priv_uint_sysctl, "IU",
	    "of those, recoveries that succeeded (each with a GL2 flush)");
	SYSCTL_ADD_BOOL(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gpu_dead", CTLFLAG_RD, &sc->gpu_dead, 0,
	    "the device was given up: client work fails until detach");
	SYSCTL_ADD_ULONG(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "gl2_parked_pages", CTLFLAG_RD, &sc->gl2_parked_pages,
	    "freed client pages waiting for a GL2 flush");

	/*
	 * Stage 1 (kenv hw.atrium_rdna2.psp=N): 1 KM ring on the platform PSP
	 * and LOAD_TOC, 2 adds SETUP_TMR, 3 every GFX/SDMA image, 4 RLC
	 * autoload. Off by default; detach destroys the TMR and ring again.
	 */
	{
		int psp = 0, err;

		TUNABLE_INT_FETCH("hw.atrium_rdna2.psp", &psp);
		if (psp) {
			/* GFX already up (an earlier driver run): reset first. */
			if (psp >= 3 && rdna2_rlc_running(sc))
				(void)rdna2_gfx_reset(sc, "attach");
			err = rdna2_psp_start(sc, psp);
			device_printf(dev, "stage 1 PSP level %d: %s (%d)\n",
			    psp, err == 0 ? "done" : "failed", err);
			if (err == 0 && psp >= 4) {
				int gmc = 0, client = 0, sdma = 0;

				/* RLC autoload runs on its own; give it 100 ms. */
				pause("rdna2rl", hz / 10);
				rdna2_report_state(sc, "post-autoload");
				/* An earlier run may have left it on. */
				if (rdna2_pg_off(sc, "attach") != 0) {
					rdna2_detach(dev);
					return (ENXIO);
				}
				/*
				 * kenv hw.atrium_rdna2.gmc: 1 GART + IH (stage
				 * 3); 2 the CP check, its fault; 3 a fence by
				 * interrupt; 4 a shader dispatch (stage 4); 5
				 * two VMs (stage 5a); 6 two queues, one reset
				 * alone (stage 5b). hw.atrium_rdna2.sdma=1
				 * adds the SDMA check (stage 7).
				 */
				power_samples(sc, "GC up, no GMC");
				TUNABLE_INT_FETCH("hw.atrium_rdna2.gmc", &gmc);
				if (gmc) {
					err = rdna2_gmc_start(sc);
					device_printf(dev, "stage 3 GMC/IH: "
					    "%s (%d)\n", err == 0 ? "done" :
					    "failed", err);
					/*
					 * kenv hw.atrium_rdna2.gfx=1: the
					 * graphics queue check (stage 9b).
					 */
					int gfx = 0;

					TUNABLE_INT_FETCH("hw.atrium_rdna2.gfx",
					    &gfx);
					if (err == 0 && gfx) {
						err = rdna2_gq_test(sc, gfx);
						device_printf(dev, "gfx queue "
						    "check (stage 9b): %s (%d)"
						    "%s\n", err == 0 ? "passed" :
						    "FAILED", err, err == 0 ?
						    "; offered to clients" : "");
						/* Clients get one if it ran. */
						sc->gfx_offer = err == 0;
						err = 0;
					}
					/* kenv hw.atrium_rdna2.client=1. */
					TUNABLE_INT_FETCH(
					    "hw.atrium_rdna2.client", &client);
					if (err == 0 && client) {
						copy_detect(sc);
						int gfxoff = 1;

						err = rdna2_fe_start(sc);
						gmc = 1;	/* no self-tests */
						/* kenv hw.atrium_rdna2.gfxoff=0: off. */
						TUNABLE_INT_FETCH(
						    "hw.atrium_rdna2.gfxoff",
						    &gfxoff);
						if (err == 0 && gfxoff)
							(void)rdna2_gfxoff_start(
							    sc);
					}
					if (err == 0 && gmc >= 2) {
						err = rdna2_cp_test(sc,
						    MIN(gmc, 5));
						device_printf(dev, "CP check "
						    "(gmc=%d): %s (%d)\n", gmc,
						    err == 0 ? "passed" :
						    "FAILED", err);
					}
					if (err == 0 && gmc >= 6) {
						err = rdna2_hq_test(sc);
						device_printf(dev, "queue "
						    "check (stage 5b): %s "
						    "(%d)\n", err == 0 ?
						    "passed" : "FAILED", err);
					}
					TUNABLE_INT_FETCH(
					    "hw.atrium_rdna2.sdma", &sdma);
					if (err == 0 && sdma) {
						err = rdna2_sdma_test(sc);
						device_printf(dev, "SDMA check "
						    "(stage 7): %s (%d)\n",
						    err == 0 ? "passed" :
						    "FAILED", err);
					}
				}
			}
			power_samples(sc, err == 0 ? "end of attach" :
			    "end of attach, after a failure");
		} else {
			device_printf(dev, "stage 1 skeleton attached; no "
			    "engine started\n");
		}
	}
	return (0);
}

static device_method_t rdna2_methods[] = {
	DEVMETHOD(device_probe,		rdna2_probe),
	DEVMETHOD(device_attach,	rdna2_attach),
	DEVMETHOD(device_detach,	rdna2_detach),
	DEVMETHOD(device_shutdown,	rdna2_shutdown),
	DEVMETHOD_END
};

static driver_t rdna2_driver = {
	"atrium_gpu_amd_rdna2",
	rdna2_methods,
	sizeof(struct rdna2_softc),
};

DRIVER_MODULE(atrium_gpu_amd_rdna2, pci, rdna2_driver, NULL, NULL);
MODULE_DEPEND(atrium_gpu_amd_rdna2, pci, 1, 1, 1);
MODULE_VERSION(atrium_gpu_amd_rdna2, 1);
