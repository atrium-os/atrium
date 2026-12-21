/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_fe.c — the C side of the RDNA2 client node (stage 5c,
 * docs/spec/atrium-gpu-amd-rdna2.md). The node, /dev/atrium-gpuN, speaks
 * the same ABI as the RDNA4 module (atrium_gpu_amd_abi.h); its front-end
 * (ioctls, fd objects, completions) is Rust, in fe/. This file is what that
 * front-end calls into: BO pages, VMs (rdna2_vm.c) and queues (rdna2_hq.c)
 * under the locks they need, the cdev, and one service task that the
 * interrupt and a 100 ms tick both queue, which retires completions and
 * handles faults and hangs (rdna2_rs_fe_service).
 *
 * Off unless kenv hw.atrium_rdna2.client=1 (with psp=4, gmc=1). Detach is
 * refused while any client object (VM, BO, queue, syncobj) is still open.
 */
#include "rdna2.h"

#include <sys/conf.h>
#include <sys/sx.h>
#include <sys/taskqueue.h>

#include <vm/vm.h>
#include <vm/pmap.h>

MALLOC_DEFINE(M_RDNA2FE, "rdna2fe", "RDNA2 client node");

/* The Rust front-end (fe/). */
int	rdna2_rs_open(struct cdev *, int, int, struct thread *);
int	rdna2_rs_ioctl(struct cdev *, u_long, caddr_t, int, struct thread *);
void	rdna2_rs_fe_service(struct rdna2_softc *, uint32_t);
void	*rdna2_rs_fe_new(struct rdna2_softc *);
void	rdna2_rs_fe_free(void *);

static struct cdevsw rdna2_cdevsw = {
	.d_version =	D_VERSION,
	.d_name =	"atrium-gpu",
	.d_open =	rdna2_rs_open,
	.d_ioctl =	rdna2_rs_ioctl,
};

/* --- what the front-end calls --- */

struct rdna2_softc *
rdna2_fe_cdev_softc(struct cdev *cdev)
{
	return (cdev->si_drv1);
}

void *
rdna2_fe_state(struct rdna2_softc *sc)
{
	return (sc->fe_state);
}

void
rdna2_fe_obj(struct rdna2_softc *sc, u_int kind, int delta)
{
	if (kind < RDNA2_FE_NKINDS)
		atomic_add_int(&sc->fe_objs[kind], delta);
}

/* A BO's backing: `npages` system pages, each its own contigmalloc page. */
struct rdna2_fe_bo {
	size_t	npages;
	void	*kva[];
};

void *
rdna2_fe_bo_new(struct rdna2_softc *sc __unused, size_t npages)
{
	struct rdna2_fe_bo *bo;
	size_t i;

	if (npages == 0 || npages > RDNA2_FE_BO_MAX_PAGES)
		return (NULL);
	bo = malloc(sizeof(*bo) + npages * sizeof(void *), M_RDNA2FE,
	    M_WAITOK | M_ZERO);
	bo->npages = npages;
	for (i = 0; i < npages; i++) {
		bo->kva[i] = contigmalloc(PAGE_SIZE, M_RDNA2FE,
		    M_NOWAIT | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		if (bo->kva[i] == NULL) {
			rdna2_fe_bo_free(bo);
			return (NULL);
		}
	}
	return (bo);
}

void
rdna2_fe_bo_free(void *p)
{
	struct rdna2_fe_bo *bo = p;
	size_t i;

	for (i = 0; i < bo->npages; i++)
		if (bo->kva[i] != NULL)
			contigfree(bo->kva[i], PAGE_SIZE, M_RDNA2FE);
	free(bo, M_RDNA2FE);
}

void *
rdna2_fe_bo_kva(void *p, size_t i)
{
	struct rdna2_fe_bo *bo = p;

	return (i < bo->npages ? bo->kva[i] : NULL);
}

static uint64_t
rdna2_fe_bo_pa(void *p, size_t i)
{
	struct rdna2_fe_bo *bo = p;

	return (i < bo->npages ? vtophys(bo->kva[i]) : 0);
}

/* VMs: every VM operation under sc->vm_sx (the table pool is shared). */
void *
rdna2_fe_vm_new(struct rdna2_softc *sc, int *err)
{
	struct rdna2_vm *vm;

	vm = malloc(sizeof(*vm), M_RDNA2FE, M_WAITOK | M_ZERO);
	sx_xlock(&sc->vm_sx);
	*err = rdna2_vm_create(sc, vm);
	if (*err != 0 && vm->vmid != 0)
		rdna2_vm_destroy(sc, vm);
	sx_xunlock(&sc->vm_sx);
	if (*err != 0) {
		free(vm, M_RDNA2FE);
		return (NULL);
	}
	return (vm);
}

void
rdna2_fe_vm_free(struct rdna2_softc *sc, void *vm)
{
	sx_xlock(&sc->vm_sx);
	rdna2_vm_destroy(sc, vm);
	sx_xunlock(&sc->vm_sx);
	free(vm, M_RDNA2FE);
}

u_int
rdna2_fe_vm_vmid(void *vm)
{
	return (((struct rdna2_vm *)vm)->vmid);
}

/* Map (pa != 0) or unmap (pa == 0) `n` pages of a BO from `va`, then flush. */
int
rdna2_fe_vm_map_bo(struct rdna2_softc *sc, void *vm, uint64_t va, void *bo,
    size_t n, uint64_t prot)
{
	size_t i;
	int err = 0;

	sx_xlock(&sc->vm_sx);
	for (i = 0; i < n && err == 0; i++) {
		if (bo != NULL)
			err = rdna2_vm_map(sc, vm, va + i * PAGE_SIZE,
			    rdna2_fe_bo_pa(bo, i), prot);
		else
			(void)rdna2_vm_unmap(sc, vm, va + i * PAGE_SIZE);
	}
	if (err != 0)	/* take back what was mapped */
		while (i-- > 0)
			(void)rdna2_vm_unmap(sc, vm, va + i * PAGE_SIZE);
	if (rdna2_vm_flush(sc, vm) != 0 && err == 0)
		err = EIO;
	sx_xunlock(&sc->vm_sx);
	return (err);
}

/* Queues: one HQD each, from MEC1's free slots (pipe 0 queue 0 is kept). */
void *
rdna2_fe_q_new(struct rdna2_softc *sc, int *err)
{
	struct rdna2_hq *q;
	u_int slot;

	q = malloc(sizeof(*q), M_RDNA2FE, M_WAITOK | M_ZERO);
	mtx_lock(&sc->hq_mtx);
	/* A slot whose HQD would not stop (hq_bad) waits for the reset. */
	for (slot = 1; slot < RDNA2_HQ_PIPES * RDNA2_HQ_QUEUES; slot++)
		if (((sc->hq_slots | sc->hq_bad) & (1u << slot)) == 0)
			break;
	if (slot == RDNA2_HQ_PIPES * RDNA2_HQ_QUEUES) {
		mtx_unlock(&sc->hq_mtx);
		free(q, M_RDNA2FE);
		*err = EBUSY;
		return (NULL);
	}
	sc->hq_slots |= 1u << slot;
	mtx_unlock(&sc->hq_mtx);
	/* Spread over the pipes: slot k is pipe k % 4, queue k / 4. */
	*err = rdna2_hq_create(sc, q, slot % RDNA2_HQ_PIPES,
	    slot / RDNA2_HQ_PIPES);
	if (*err != 0) {
		rdna2_fe_q_free(sc, q);
		return (NULL);
	}
	return (q);
}

/* Stopped: the MEC no longer runs it or writes its fence. */
void
rdna2_fe_q_stop(struct rdna2_softc *sc, void *q)
{
	rdna2_hq_stop(sc, q);
}

void
rdna2_fe_q_free(struct rdna2_softc *sc, void *p)
{
	struct rdna2_hq *q = p;
	u_int slot = q->pipe + q->queue * RDNA2_HQ_PIPES;

	rdna2_hq_stop(sc, q);
	/* Stopped: the MEC no longer reads its pages. */
	rdna2_hq_free(q);
	mtx_lock(&sc->hq_mtx);
	sc->hq_slots &= ~(1u << slot);
	mtx_unlock(&sc->hq_mtx);
	free(q, M_RDNA2FE);
}

/* One IB of `dw` dwords at `va` under `vmid`, then a fence. */
int
rdna2_fe_q_submit(struct rdna2_softc *sc, void *q, uint64_t va, u_int dw,
    u_int vmid, uint32_t *seq)
{
	uint32_t ib[4];

	rdna2_pkt_ib(ib, va, dw, vmid);
	((struct rdna2_hq *)q)->vmid = vmid;
	return (rdna2_hq_submit(sc, q, ib, 4, seq));
}

bool
rdna2_fe_q_done(void *q, uint32_t seq)
{
	return (rdna2_hq_done(q, seq));
}

int
rdna2_fe_q_reset(struct rdna2_softc *sc, void *q)
{
	return (rdna2_hq_reset(sc, q));
}

/* Did the CP stop moving on this queue? (rptr report, dwords) */
uint32_t
rdna2_fe_q_rptr(void *q)
{
	return (rdna2_hq_rptr(q));
}

void
rdna2_fe_q_report(struct rdna2_softc *sc, void *q, const char *why)
{
	rdna2_hq_report(sc, q, why);
}

uint64_t
rdna2_fe_irqs(struct rdna2_softc *sc, int *msi)
{
	*msi = sc->msi;
	return (sc->ih_irqs);
}

int
rdna2_fe_ticks(void)
{
	return (ticks);
}

int
rdna2_fe_hz(void)
{
	return (hz);
}

/* --- the service task --- */

static void
fe_task(void *arg, int pending __unused)
{
	struct rdna2_softc *sc = arg;
	uint32_t faults;

	faults = atomic_readandclear_32(&sc->fe_fault_vmids);
	if (faults != 0)
		rdna2_gmc_fault_clear(sc);
	rdna2_rs_fe_service(sc, faults);
}

/* From the IH handler (any context). */
void
rdna2_fe_kick(struct rdna2_softc *sc, uint32_t fault_vmids)
{
	if (!sc->fe_on)
		return;
	if (fault_vmids != 0)
		atomic_set_32(&sc->fe_fault_vmids, fault_vmids);
	taskqueue_enqueue(sc->fe_tq, &sc->fe_task);
}

static void
fe_tick(void *arg)
{
	struct rdna2_softc *sc = arg;

	if (!sc->fe_on)		/* rdna2_fe_stop drains us next */
		return;
	(void)rdna2_ih_drain(sc, NULL);	/* catches an interrupt lost */
	rdna2_hq_idle(sc);
	taskqueue_enqueue(sc->fe_tq, &sc->fe_task);
	callout_schedule(&sc->fe_callout, hz / 10);
}

int
rdna2_fe_start(struct rdna2_softc *sc)
{
	struct make_dev_args a;
	int err, unit;

	if (!sc->gmc_on)
		return (ENXIO);
	if ((err = rdna2_vm_init(sc)) != 0)
		return (err);
	sx_init(&sc->vm_sx, "rdna2 vm");
	sc->fe_state = rdna2_rs_fe_new(sc);
	TASK_INIT(&sc->fe_task, 0, fe_task, sc);
	sc->fe_tq = taskqueue_create("rdna2fe", M_WAITOK,
	    taskqueue_thread_enqueue, &sc->fe_tq);
	taskqueue_start_threads(&sc->fe_tq, 1, PI_DISK, "%s fe",
	    device_get_nameunit(sc->dev));
	callout_init(&sc->fe_callout, 1);
	sc->fe_on = true;
	callout_reset(&sc->fe_callout, hz / 10, fe_tick, sc);

	make_dev_args_init(&a);
	a.mda_devsw = &rdna2_cdevsw;
	a.mda_uid = UID_ROOT;
	a.mda_gid = GID_WHEEL;
	a.mda_mode = 0600;
	a.mda_si_drv1 = sc;
	a.mda_flags = MAKEDEV_CHECKNAME | MAKEDEV_WAITOK;
	/* The first free atrium-gpuN: an RDNA4 module may hold 0. */
	for (unit = 0, err = EEXIST; unit < 8 && err == EEXIST; unit++)
		err = make_dev_s(&a, &sc->fe_cdev, "atrium-gpu%d", unit);
	if (err != 0) {
		device_printf(sc->dev, "fe: no /dev/atrium-gpuN (%d)\n", err);
		rdna2_fe_stop(sc);
		return (err);
	}
	device_printf(sc->dev, "fe: client node /dev/%s\n",
	    devtoname(sc->fe_cdev));
	return (0);
}

/* EBUSY while a client object is open; the caller then keeps the device. */
int
rdna2_fe_stop(struct rdna2_softc *sc)
{
	if (!sc->fe_on)
		return (0);
	if (sc->fe_cdev != NULL)
		destroy_dev(sc->fe_cdev);	/* waits for threads inside */
	sc->fe_cdev = NULL;
	if (sc->fe_objs[RDNA2_FE_VM] + sc->fe_objs[RDNA2_FE_BO] +
	    sc->fe_objs[RDNA2_FE_QUEUE] + sc->fe_objs[RDNA2_FE_SYNCOBJ] != 0) {
		device_printf(sc->dev, "fe: still open: %u VMs, %u BOs, %u "
		    "queues, %u syncobjs\n", sc->fe_objs[RDNA2_FE_VM],
		    sc->fe_objs[RDNA2_FE_BO], sc->fe_objs[RDNA2_FE_QUEUE],
		    sc->fe_objs[RDNA2_FE_SYNCOBJ]);
		return (EBUSY);
	}
	/*
	 * Under ih_mtx: an interrupt that drains IH kicks the task with
	 * ih_mtx held, so after this none can queue it on a freed taskqueue.
	 */
	mtx_lock(&sc->ih_mtx);
	sc->fe_on = false;
	mtx_unlock(&sc->ih_mtx);
	callout_drain(&sc->fe_callout);
	taskqueue_drain(sc->fe_tq, &sc->fe_task);
	taskqueue_free(sc->fe_tq);
	sc->fe_tq = NULL;
	rdna2_rs_fe_free(sc->fe_state);
	sc->fe_state = NULL;
	sx_destroy(&sc->vm_sx);
	return (0);
}
