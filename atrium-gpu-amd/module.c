/*
 * atrium-gpu-amd — from-scratch FreeBSD kernel driver for AMD RDNA4 GPUs.
 *
 * KERNEL side of the Atrium GPU split, exercised against the gpusim functional
 * model (vendor 0x1002 / device 0x7550) before real silicon. This file owns
 * newbus probe/attach/detach, the /dev/atrium-gpu0 cdev, and resource
 * teardown; the per-block work lives in firmware.c / gmc.c / bo.c / cp.c
 * (design §4.2). The client-facing front-end (ioctls, VM / BO / syncobj fd
 * objects) is Rust since 2026-11 (rs/README.md); the milestone notes below
 * name the C files it replaced. Milestones (§8):
 *
 *   M1  PCI bring-up + BAR map + first register read (GRBM_STATUS), gated
 *       behind COMMAND.MSE/BME.
 *   M2  cold -> alive: reset, CP firmware load, MES init (firmware.c).
 *   M3  GPUVM + PM4 submit -> fence write-back (gmc.c + cp.c).
 *   M4  compute DISPATCH -> results that depend on input (cp.c, SoftwareBackend).
 *   M5  the userspace ABI: a BO + submit interface on /dev/atrium-gpu0
 *       (ioctl.c + abi header). The submit/compute proofs that M3/M4 ran as
 *       attach self-tests now run from userspace (tests/atrium_gpu_test.c) —
 *       attach just brings the device up and publishes the cdev.
 *   M6  graphics: a DRAW_INDEX_AUTO over the gfx ring rasterizes a triangle
 *       list into a render target (cp.c amd_set_draw + SET_DRAW ioctl); the
 *       test renders a solid quad and reads the pixels back.
 *   M7  interrupt-driven completion: MSI-X + an ISR draining the IH ring
 *       (irq.c), so a RELEASE_MEM end-of-pipe IRQ reaches the guest rather
 *       than relying on the model's synchronous drain. GET_IRQS exposes the
 *       serviced count; non-fatal fallback to poll mode if MSI-X is absent.
 *   M8  blocking fence-wait: IOC_WAIT_FENCE sleeps (msleep) until a fence
 *       word in a BO reaches a value — woken by the ISR — or times out, the
 *       GPU-sync primitive a real client uses instead of busy-polling.
 *   M9a fd-as-handle: a buffer object is a struct file (bo.c), not an integer
 *       in a table — lifetime is the fd refcount, it is SCM_RIGHTS-passable,
 *       and BO_CREATE returns an fd that write/read/submit/wait resolve via
 *       fget. The first step of converging the bring-up ABI toward v2.
 *   M9b kqueue-native sync: WAIT_FENCE is replaced by a timeline syncobj fd
 *       (sync.c) a submission signals on completion; userspace waits blocking
 *       (SYNCOBJ_WAIT) or via kqueue (the fd is EVFILT_READ-able). The BSD-
 *       native completion path a Fresco compositor folds into one kevent().
 *   M9c per-process address spaces: VM_CREATE makes a vm_fd with its own VMID
 *       and page tables (vm.c); BOs are created + mapped in a VM, submits run
 *       under it. The same GPU-VA in two VMs resolves to different memory —
 *       per-context isolation, the foundation for Portcullis-jailed clients.
 *   M9d bind apart from submit (v2 principle 4): BO_CREATE allocates memory
 *       only; VM_BIND maps a BO into a VM at a VA. A BO is unbound until then
 *       and can be bound once. Completes the v2 memory model's shape.
 *   M9e user-mode queues (ABI-v2 §5.9): QUEUE_MAP programs a queue (the
 *       privileged part); userspace mmap()s the BAR2 doorbell (d_mmap_single,
 *       owner-only, revocable; queue.c) and rings it directly, off the syscall path. The doorbell page is the
 *       capability — the current AMD/MES direction, expressed BSD-natively.
 *   M9f device discovery (ABI-v2 §5.1): QUERY_CAPS returns a TLV of caps
 *       (ABI version, vendor, feature bits) userspace walks, skipping any it
 *       does not recognize — the forward-compatible probe Mesa needs.
 *
 * WHY one kmod (not the §4.1 three-kmod pci/gpu/display split): there is no
 * display engine yet, so a separate PCI module would buy nothing. WHY the
 * §4.2 per-file split now: M5 adds a real userspace ABI on top of distinct
 * memory/command/bring-up blocks — each is now a coherent unit worth its own
 * file. (The split earned its keep; through M4 one file read better.)
 */
#include "atrium_gpu_amd.h"
#include "energy_compat.h"	/* <sys/energy_budget.h> on Atrium kernels */
#include "atrium_gpu_amd_abi.h"

#include <sys/module.h>
#include <sys/kernel.h>
#include <sys/priv.h>

/*
 * The amd backend: the GPUVM page-table + PM4-ring/doorbell hardware paths that
 * sit under the shared 'A' front-end (the front-end reaches them only via
 * sc->backend — see atrium_gpu_backend_ops). gpusim today, real AMD silicon
 * later, unchanged from the front-end's view. A virtio backend is a sibling
 * table over CTX_INIT / SUBMIT_3D (docs/spec/atrium-gpu-driver-architecture.md §6).
 */
/* amd backend: device capability values for the QUERY_CAPS TLV. */
static void
amd_get_caps(struct atrium_amd_softc *sc, struct atrium_gpu_backend_caps *c)
{
	c->vendor = sc->hw_kind == AMD_HW_GPUSIM ? "Atrium AMD (gpusim)" : "Atrium AMD";
	c->features = ATRIUM_GPU_FEAT_GRAPHICS | ATRIUM_GPU_FEAT_COMPUTE |
	    ATRIUM_GPU_FEAT_USER_QUEUES | ATRIUM_GPU_FEAT_SYNCOBJ |
	    ATRIUM_GPU_FEAT_VM_BIND;
	c->va_base = ATRIUM_AMD_BO_VA_BASE;
	c->va_size = (uint64_t)ATRIUM_AMD_VM_MAX_BO * PAGE_SIZE;
	c->va_align = PAGE_SIZE;
	c->vram_bytes = sc->vram.total;
	c->bind_features = ATRIUM_GPU_BIND_FEAT_READ_ONLY | ATRIUM_GPU_BIND_FEAT_EXEC |
	    ATRIUM_GPU_BIND_FEAT_UNBIND;
	/* From GC's discovered (gpusim: modelled) version, identify.c. */
	c->isa_family = sc->isa_family;
	c->isa_revision = sc->isa_revision;
	c->isa_name = sc->isa_name;
}

/*
 * The GPU's restore hook for a coordinated device reset: a device FLR wipes the
 * CP firmware + MES (and VRAM), so re-init the GFX block — re-enable GPUVM
 * paging, reload firmware, bring the MES back up. (No prepare hook: there is no
 * GFX state to save across the FLR in this model; the restore rebuilds it.)
 */
static void
amd_gpu_reset_restore(struct atrium_amd_softc *sc)
{
	(void)amd_gmc_init(sc);
	amd_firmware_load(sc);
	amd_mes_init(sc);
	amd_hwq_reset_restore(sc);	/* lets submits through again */
	amd_clear_reset_restore(sc);	/* and VRAM scrubs */
}

/*
 * Before the FLR: hold every queue (no submit, map or doorbell mmap starts
 * until restore) and drop the queue state the FLR is about to drop, revoking
 * user-mode doorbells.
 */
static void
amd_gpu_reset_prepare(struct atrium_amd_softc *sc)
{
	/* Clear lock first, released last (restore reaps under hwq locks). */
	amd_clear_reset_prepare(sc);	/* no VRAM scrub across the FLR */
	amd_hwq_reset_prepare(sc);
}

/*
 * amd backend gpu_reset (the userspace recovery ioctl): a device-lost GPU reset
 * is a DEVICE-wide FLR, so route it through the base coordinator — it quiesces
 * every IP block (the display disarms its scanout), FLRs once, then restores
 * every block (amd_gpu_reset_restore re-inits GFX; the display re-arms vblank).
 * The gpu module no longer FLRs the device by itself.
 */
static int
amd_gpu_reset(struct atrium_amd_softc *sc)
{
	return (amd_device_reset(sc));
}

#ifndef ATRIUM_BUILD_ID
#define ATRIUM_BUILD_ID "unknown"
#endif
static const char amd_build_id[] = ATRIUM_BUILD_ID;
/* Bumped when the client-visible rules change: 2 = isolation (control node,
 * exclusive queue ownership, owner-only doorbell mmap). */
#define ATRIUM_AMD_ABI_REV	5	/* 3: VM_BIND2 (read-only binds); 4: v2 cap ids, CAP_ISA; 5: VM_UNBIND */

static const struct atrium_gpu_backend_ops amd_backend = {
	.name = "amd",
	.vm_setup = amd_vm_setup,
	.vm_teardown = amd_vm_teardown,
	.bo_alloc = amd_bo_backing_alloc,
	.bo_free = amd_bo_backing_free,
	.map_page = amd_vm_map,
	.unmap_page = amd_vm_unmap,
	.submit = amd_hwq_submit,
	.export_scanout = amd_export_scanout,
	.bo_fget = amd_bo_fget,
	.syncobj_fget = amd_syncobj_fget,
	.syncobj_signal = amd_syncobj_signal,
	.syncobj_fail = amd_syncobj_fail,
	.syncobj_watch = amd_syncobj_watch,
	.syncobj_ready = amd_syncobj_ready,
	.mmap_single = amd_hwq_mmap_single,
	.get_caps = amd_get_caps,
	.queue_map = amd_hwq_map,
	.gpu_reset = amd_gpu_reset,
	.sched = amd_sched,
	.powergate = amd_powergate,
};

/*
 * Release everything attach acquired: the cdev, the DMA pages (page tables,
 * IH, BOs), and the two BAR resources. Safe to call partway through a failed
 * attach — every field is NULL/zero until its step runs (sc->dev is set
 * first). Used by both the attach error paths and detach.
 */
static void
amd_teardown(struct atrium_amd_softc *sc)
{
	/*
	 * Stop the base ISR routing end-of-pipe interrupts into this module FIRST:
	 * amd_ih_set_handler clears the slot under sc->lock, which serializes against
	 * a firing ISR, so once it returns no interrupt can call amd_eop_handler (in
	 * this module's text, about to be unloaded).
	 */
	amd_ih_set_handler(sc, ATRIUM_AMD_IH_CAUSE_EOP, NULL);
	amd_ih_set_handler(sc, ATRIUM_AMD_IH_CAUSE_VM_FAULT, NULL);
	if (!amd_is_si(sc))
		amd_reset_register(sc, ATRIUM_AMD_IP_GPU, NULL, NULL);
	if (sc->ctl_cdev != NULL) {
		destroy_dev(sc->ctl_cdev);
		sc->ctl_cdev = NULL;
	}
	if (sc->cdev != NULL) {
		destroy_dev(sc->cdev);
		sc->cdev = NULL;
	}
	/* After destroy_dev: no ioctl, mmap or cdevpriv dtor is still running.
	 * The clear engine goes first: it uses the null page directory. */
	if (!amd_is_si(sc))
		amd_clear_fini(sc);
	amd_hwq_fini(sc);
	/* Silicon: the kernel queue and the IV consumer, after the queues
	 * are stopped. */
	amd_si_client_down(sc);
	/*
	 * Reset this module's footprint in the SHARED softc back to the pristine
	 * state the base left it in, so a re-attach (driver hot-swap,
	 * docs/spec/gpu-driver-hotswap.md Protocol A) starts clean. (The
	 * completions the ISR owed went with the Rust state in amd_hwq_fini.)
	 */
	sc->backend = NULL;	/* points into this module; gone after kldunload */
	/*
	 * The IH ring + ISR, the BAR resources, and the softc mutex all belong to
	 * the base (pci) module; it releases them on its own detach. This GPU module
	 * only tears down what it set up (the cdev + its IH handler registration).
	 */
}

static int
atrium_amd_probe(device_t dev)
{
	const char *name = device_get_name(dev);

	/* The base module names our child "atrium_gpu_amd" (our driver name), so
	 * only we probe it; confirm + claim it. */
	if (name != NULL && strcmp(name, "atrium_gpu_amd") == 0) {
		device_set_desc(dev, amd_is_si(device_get_softc(
		    device_get_parent(dev))) ? "Atrium AMD RDNA4 GPU" :
		    "Atrium AMD RDNA4 GPU (gpusim)");
		return (BUS_PROBE_DEFAULT);
	}
	return (ENXIO);
}

static uint64_t
amd_energy_demand_mw(void *arg, int posture __unused)
{
	struct atrium_amd_softc *sc = arg;

	if (amd_is_si(sc))
		return (amd_si_energy_demand_mw(sc));
	return (amd_mmio_read32(sc, regSCHED_POWER_DEMAND_MW));
}

static void
amd_energy_actuate(void *arg, uint64_t mw, int posture)
{
	struct atrium_amd_softc *sc = arg;

	if (amd_is_si(sc)) {
		amd_si_energy_actuate(sc, mw, posture);
		return;
	}
	/*
	 * Posture set-point first (the GPU maps it to gating depth + DVFS
	 * headroom in the model), then the granted budget ceiling — one
	 * actuator, posture then cap (atrium-power-posture.md §5).
	 */
	amd_mmio_write32(sc, regSCHED_POWER_POSTURE,
	    posture < 0 ? 0 : (posture > 10 ? 10 : (uint32_t)posture));
	amd_mmio_write32(sc, regSCHED_POWER_BUDGET_MW,
	    mw > UINT32_MAX ? UINT32_MAX : (uint32_t)mw);
}

static int atrium_amd_publish(device_t dev, struct atrium_amd_softc *sc);

/*
 * Host-only ("!CTLFLAG_PRISON") sysctl handler shared by broker_lease and
 * compositor_lease ("<jail>:<uid>" or "" for none; docs/spec/gpu-brokerd.md
 * §2.3, §4.1). Changing a lease does not evict existing open fds; per-ioctl
 * checks enforce the active lease immediately on the next call.
 */
static int
amd_lease_sysctl(struct atrium_amd_softc *sc, int *lease_set,
    uid_t *lease_uid, char *lease_jail, size_t jail_sz, const char *label,
    struct sysctl_oid *oidp, struct sysctl_req *req)
{
	char buf[MAXHOSTNAMELEN + 16];
	char *colon, *end;
	u_long uid;
	int err;

	if (req->newptr != NULL &&
	    (err = priv_check(req->td, PRIV_DRIVER)) != 0)
		return (err);

	mtx_lock(&sc->lock);
	if (*lease_set)
		snprintf(buf, sizeof(buf), "%s:%u", lease_jail,
		    (unsigned)*lease_uid);
	else
		buf[0] = '\0';
	mtx_unlock(&sc->lock);

	err = sysctl_handle_string(oidp, buf, sizeof(buf), req);
	if (err != 0 || req->newptr == NULL)
		return (err);

	if (buf[0] == '\0') {
		mtx_lock(&sc->lock);
		*lease_set = 0;
		lease_jail[0] = '\0';
		*lease_uid = 0;
		mtx_unlock(&sc->lock);
		printf("atrium-gpu-amd: %s cleared (host only)\n", label);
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

	mtx_lock(&sc->lock);
	strlcpy(lease_jail, buf, jail_sz);
	*lease_uid = (uid_t)uid;
	*lease_set = 1;
	mtx_unlock(&sc->lock);
	printf("atrium-gpu-amd: %s leased to jail %s uid %lu\n",
	    label, buf, uid);
	return (0);
}

static int
amd_broker_lease_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;

	return (amd_lease_sysctl(sc, &sc->broker_lease_set,
	    &sc->broker_lease_uid, sc->broker_lease_jail,
	    sizeof(sc->broker_lease_jail), "broker_lease", oidp, req));
}

static int
amd_compositor_lease_sysctl(SYSCTL_HANDLER_ARGS)
{
	struct atrium_amd_softc *sc = arg1;

	return (amd_lease_sysctl(sc, &sc->compositor_lease_set,
	    &sc->compositor_lease_uid, sc->compositor_lease_jail,
	    sizeof(sc->compositor_lease_jail), "compositor_lease", oidp, req));
}

static void
amd_register_lease_sysctls(device_t dev, struct atrium_amd_softc *sc)
{
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "broker_lease", CTLTYPE_STRING | CTLFLAG_RW | CTLFLAG_MPSAFE,
	    sc, 0, amd_broker_lease_sysctl, "A",
	    "GPU broker control-node lease (<jail>:<uid>, host-only)");
	SYSCTL_ADD_PROC(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO,
	    "compositor_lease", CTLTYPE_STRING | CTLFLAG_RW | CTLFLAG_MPSAFE,
	    sc, 0, amd_compositor_lease_sysctl, "A",
	    "GPU compositor CRITICAL-priority lease (<jail>:<uid>, host-only)");
}

/*
 * Silicon (stage 5c-2a): the base module has brought the card up and left it
 * idle (amd_si_attach); none of gpusim's bring-up or register model applies.
 * The same Rust front-end runs over the silicon backend (si_client.c): VMs,
 * System BOs and compute SUBMIT on the kernel compute queue. No VRAM clear
 * engine, device reset, scheduler, power gating or energy member yet.
 */
static int
atrium_amd_attach_si(device_t dev, struct atrium_amd_softc *sc)
{
	int err;

	sc->backend = &amd_si_backend;
	SYSCTL_ADD_STRING(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO, "build_id",
	    CTLFLAG_RD, __DECONST(char *, amd_build_id), 0,
	    "driver build (git describe; -dirty = untested tree)");
	SYSCTL_ADD_INT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO, "abi_rev",
	    CTLFLAG_RD, NULL, ATRIUM_AMD_ABI_REV, "client ABI revision");
	amd_register_lease_sysctls(dev, sc);
	if ((err = amd_hwq_init(sc, dev)) != 0) {
		device_printf(dev, "queue isolation init failed: %d\n", err);
		amd_teardown(sc);
		return (err);
	}
	amd_ih_set_handler(sc, ATRIUM_AMD_IH_CAUSE_EOP, amd_eop_handler);
	amd_ih_set_handler(sc, ATRIUM_AMD_IH_CAUSE_VM_FAULT, amd_fault_handler);
	if ((err = amd_si_client_up(sc)) != 0) {
		device_printf(dev, "silicon client node: kernel queue not up "
		    "(%d)\n", err);
		amd_teardown(sc);
		return (err);
	}
	err = atrium_amd_publish(dev, sc);
	if (err == 0)
		sc->energy_member = energy_member_register("gpu0",
		    amd_energy_demand_mw, amd_energy_actuate, sc, 1);
	return (err);
}

static int
atrium_amd_attach(device_t dev)
{
	/*
	 * The base (pci) module owns the device: it mapped the BARs into the
	 * SHARED softc and set sc->dev to the PCI device. We attach to its
	 * "atrium_gpu" child and do the GPU compute/render bring-up against that
	 * shared softc (every helper takes `sc` and uses sc->dev, so they work
	 * unchanged). BAR mapping + the softc mutex are the base module's.
	 */
	struct atrium_amd_softc *sc = device_get_softc(device_get_parent(dev));
	uint32_t id, grbm;
	int err;

	if (amd_is_si(sc))
		return (atrium_amd_attach_si(dev, sc));

	/* This module is the amd hardware backend under the shared front-end. */
	sc->backend = &amd_backend;

	/*
	 * Identity probe: the SIM-aperture ID reads 'GPUS'. Before MSE took
	 * effect this would read 0xffffffff (the referee leaving the access
	 * unclaimed, INV-PCI-0002), so it doubles as a bring-up check. GRBM_STATUS
	 * reads 0 — the model is functional, not register-complete.
	 */
	id = amd_mmio_read32(sc, regSIM_ID);
	device_printf(dev, "identity probe = 0x%08x ('%c%c%c%c')%s\n", id,
	    (int)((id >> 24) & 0xff), (int)((id >> 16) & 0xff),
	    (int)((id >> 8) & 0xff), (int)(id & 0xff),
	    id == SIM_ID_MAGIC ? " OK" : " [UNEXPECTED — not 'GPUS']");
	grbm = amd_mmio_read32(sc, regGRBM_STATUS);
	device_printf(dev, "GRBM_STATUS = 0x%08x (gpusim models this as 0)\n",
	    grbm);

	/*
	 * GFX-block bring-up (device-reference §4): soft-reset our OWN block (the
	 * base already FLR'd the whole device at attach, so this is a cheap no-op on
	 * a cold boot; on a gpu hot-swap it clears any hung GFX engine), enable GMC
	 * paging, then load CP firmware and init the MES. Order is load-bearing; the
	 * model's referee faults a doorbell before firmware or a queue map before
	 * MES. (The IH ring + ISR are the base module's — already up before this
	 * child attached. This module never FLRs the device.)
	 */
	amd_grbm_soft_reset(sc);
	if ((err = amd_gmc_init(sc)) != 0) {
		amd_teardown(sc);
		return (err);
	}
	amd_firmware_load(sc);
	amd_mes_init(sc);

	/* Build identity for the isolation attestation gate: jaild compares
	 * build_id with the attested commit before granting `gpu`. */
	SYSCTL_ADD_STRING(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO, "build_id",
	    CTLFLAG_RD, __DECONST(char *, amd_build_id), 0,
	    "driver build (git describe; -dirty = untested tree)");
	SYSCTL_ADD_INT(device_get_sysctl_ctx(dev),
	    SYSCTL_CHILDREN(device_get_sysctl_tree(dev)), OID_AUTO, "abi_rev",
	    CTLFLAG_RD, NULL, ATRIUM_AMD_ABI_REV, "client ABI revision");
	amd_register_lease_sysctls(dev, sc);

	/* Queue locks, ownership, doorbell grants and deferred frees (queue.c). */
	if ((err = amd_hwq_init(sc, dev)) != 0) {
		device_printf(dev, "queue isolation init failed: %d\n", err);
		amd_teardown(sc);
		return (err);
	}

	/*
	 * The VRAM clear engine (clear.c): from here freed VRAM is scrubbed by
	 * the GPU and goes back into circulation. Without it, freed VRAM is
	 * only held back, never reused unscrubbed, so this is not fatal.
	 */
	if ((err = amd_clear_init(sc)) != 0)
		device_printf(dev, "VRAM clear engine init failed (%d): freed "
		    "VRAM will not be reused\n", err);

	/*
	 * Register this module's IH cause handler: the base ISR routes every
	 * end-of-pipe completion (IH_CAUSE_EOP, raised on a RELEASE_MEM fence) to
	 * amd_eop_handler, which retires it onto its syncobj. The vblank cause is
	 * the display module's — the GPU has no part in it.
	 */
	amd_ih_set_handler(sc, ATRIUM_AMD_IH_CAUSE_EOP, amd_eop_handler);
	/* VM faults (queue, VMID, page): fail that queue's work at once. */
	amd_ih_set_handler(sc, ATRIUM_AMD_IH_CAUSE_VM_FAULT, amd_fault_handler);

	/*
	 * Register the GFX block's reset hooks so a coordinated device reset re-inits
	 * it (no prepare; restore reloads firmware/MES after the FLR).
	 */
	amd_reset_register(sc, ATRIUM_AMD_IP_GPU, amd_gpu_reset_prepare,
	    amd_gpu_reset_restore);

	if ((err = atrium_amd_publish(dev, sc)) != 0)
		return (err);

	/*
	 * Energy-budget federation member (P6): the kernel water_fills
	 * the shared power cap; this device OBEYS its budget (the model
	 * throttles execution to it) and exposes demand telemetry.
	 */
	sc->energy_member = energy_member_register("gpu0",
	    amd_energy_demand_mw, amd_energy_actuate, sc, 1);
	return (0);
}

/* The client and control nodes. */
static int
atrium_amd_publish(device_t dev, struct atrium_amd_softc *sc)
{
	int err;

	/*
	 * Publish the userspace interface. From here a user-mode driver (or the
	 * in-tree test) allocates BOs, lays PM4 rings, and submits — the M3/M4
	 * proofs now run from userspace rather than as attach self-tests.
	 */
	/*
	 * MAKEDEV_CHECKNAME so a name collision returns EEXIST instead of
	 * panicking: a clean detach destroys the cdev, but on the hot-swap path we
	 * never want a stale node to take down the kernel — fail the attach loudly
	 * instead.
	 */
	err = make_dev_p(MAKEDEV_CHECKNAME, &sc->cdev, &atrium_amd_cdevsw, NULL,
	    UID_ROOT, GID_WHEEL, 0600, "atrium-gpu%d", device_get_unit(dev));
	if (err != 0) {
		device_printf(dev, "failed to create /dev/atrium-gpu%d: %d\n",
		    device_get_unit(dev), err);
		amd_teardown(sc);
		return (err);
	}
	sc->cdev->si_drv1 = sc;

	/* The control node: device-wide reset, scheduler and power gating.
	 * Root-only, and no jail ruleset unhides it (isolation break 5). */
	err = make_dev_p(MAKEDEV_CHECKNAME, &sc->ctl_cdev,
	    &atrium_amd_ctl_cdevsw, NULL, UID_ROOT, GID_WHEEL, 0600,
	    "atrium-gpu%dctl", device_get_unit(dev));
	if (err != 0) {
		device_printf(dev, "failed to create /dev/atrium-gpu%dctl: %d\n",
		    device_get_unit(dev), err);
		amd_teardown(sc);
		return (err);
	}
	sc->ctl_cdev->si_drv1 = sc;

	device_printf(dev, "ready: /dev/atrium-gpu%d (%s backend)\n",
	    device_get_unit(dev), sc->backend->name);
	return (0);
}

static int
atrium_amd_detach(device_t dev)
{
	/*
	 * Operate on the SHARED softc owned by the base (pci) module — the same
	 * one attach used (device_get_softc(parent)). This child's own softc is
	 * unused (the driver_t declares zero softc); reading it here instead would
	 * tear down a zeroed struct (leaking the real cdev/IH ring and wrongly
	 * unregistering energy slot 0). detach mirrors attach exactly.
	 */
	struct atrium_amd_softc *sc = device_get_softc(device_get_parent(dev));

	/*
	 * BOs are fd-backed objects that outlive any single ioctl and hold a
	 * back-reference to this softc; if we freed the device while a bo_fd
	 * were still open, its eventual fo_close would touch freed memory.
	 * Refuse to detach until userspace has closed them. (A later milestone
	 * can replace this with a device refcount the BOs hold.)
	 */
	if (sc->bo_count > 0 || sc->vm_count > 0)
		return (EBUSY);
	/* The same for syncobj fds (submit/commit fences): their fo_close is
	 * this module's code, so unloading under one panics at its close. */
	if (atomic_load_int(&sc->syncobj_count) > 0)
		return (EBUSY);
	/* A doorbell grant's pager object, or a deferred BO free, still points
	 * into this module's code. */
	if (amd_hwq_busy_refs(sc) > 0)
		return (EBUSY);

	if (sc->energy_member >= 0) {
		energy_member_unregister(sc->energy_member);
		sc->energy_member = -1;
	}
	amd_teardown(sc);
	return (0);
}

static int
atrium_amd_suspend(device_t dev)
{
	struct atrium_amd_softc *sc = device_get_softc(device_get_parent(dev));

	if (amd_is_si(sc))
		amd_si_client_suspend(sc);
	else
		amd_gpu_reset_prepare(sc);
	return (0);
}

static int
atrium_amd_resume(device_t dev)
{
	struct atrium_amd_softc *sc = device_get_softc(device_get_parent(dev));

	if (amd_is_si(sc))
		amd_si_client_resume(sc);
	else
		amd_gpu_reset_restore(sc);
	return (0);
}

static device_method_t atrium_amd_methods[] = {
	DEVMETHOD(device_probe,		atrium_amd_probe),
	DEVMETHOD(device_attach,	atrium_amd_attach),
	DEVMETHOD(device_detach,	atrium_amd_detach),
	DEVMETHOD(device_suspend,	atrium_amd_suspend),
	DEVMETHOD(device_resume,	atrium_amd_resume),
	DEVMETHOD_END
};

static driver_t atrium_amd_driver = {
	"atrium_gpu_amd",
	atrium_amd_methods,
	0,	/* no per-child softc: all state lives in the base's SHARED softc,
		 * reached via device_get_softc(device_get_parent(dev)). Declaring a
		 * child softc here is the trap that made detach use the wrong struct. */
};

/* Attach to the "atrium_gpu" child of the base (pci) module, not `pci`. */
DRIVER_MODULE(atrium_gpu_amd, atrium_gpu_amd_pci, atrium_amd_driver, NULL, NULL);
MODULE_DEPEND(atrium_gpu_amd, atrium_gpu_amd_pci, 1, 1, 1);
MODULE_VERSION(atrium_gpu_amd, 1);
