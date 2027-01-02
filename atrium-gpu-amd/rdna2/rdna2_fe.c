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
#include "rdna2_gc.h"
#include "../atrium_gpu_amd_abi.h"

#include <sys/conf.h>
#include <sys/fcntl.h>
#include <sys/file.h>
#include <sys/ucred.h>
#include <sys/jail.h>
#include <sys/sx.h>
#include <sys/taskqueue.h>

#include <sys/lock.h>
#include <sys/mman.h>
#include <sys/priv.h>
#include <sys/proc.h>
#include <sys/rwlock.h>
#include <sys/refcount.h>
#include <vm/vm.h>
#include <vm/pmap.h>
#include <vm/vm_extern.h>
#include <vm/vm_object.h>
#include <vm/vm_page.h>
#include <vm/vm_pager.h>

MALLOC_DEFINE(M_RDNA2FE, "rdna2fe", "RDNA2 client node");

/* The Rust front-end (fe/). */
int	rdna2_rs_open(struct cdev *, int, int, struct thread *);
int	rdna2_rs_ioctl(struct cdev *, u_long, caddr_t, int, struct thread *);
int	rdna2_rs_ctl_open(struct cdev *, int, int, struct thread *);
int	rdna2_rs_ctl_ioctl(struct cdev *, u_long, caddr_t, int, struct thread *);
void	rdna2_rs_fe_service(struct rdna2_softc *, uint32_t);
void	*rdna2_rs_fe_new(struct rdna2_softc *);
void	rdna2_rs_fe_free(void *);

static struct cdevsw rdna2_cdevsw = {
	.d_version =	D_VERSION,
	.d_name =	"atrium-gpu",
	.d_open =	rdna2_rs_open,
	.d_ioctl =	rdna2_rs_ioctl,
};

/* The control node: mints clients and handles broker control ioctls. */
static struct cdevsw rdna2_ctl_cdevsw = {
	.d_version =	D_VERSION,
	.d_name =	"atrium-gpuctl",
	.d_open =	rdna2_rs_ctl_open,
	.d_ioctl =	rdna2_rs_ctl_ioctl,
};

/* --- what the front-end calls --- */

struct rdna2_softc *
rdna2_fe_cdev_softc(struct cdev *cdev)
{
	return (cdev->si_drv1);
}

int
rdna2_fe_priv_driver(void)
{
	return (priv_check(curthread, PRIV_DRIVER));
}

static int
rdna2_fe_lease_check_cur(struct rdna2_softc *sc, int *lease_set,
    uid_t *lease_uid, char *lease_jail, size_t jail_sz,
    int allow_host_priv_when_unset)
{
	char jail[MAXHOSTNAMELEN];
	struct ucred *cr = curthread->td_ucred;
	struct prison *pr = cr->cr_prison;
	uid_t uid;
	int set, match;

	mtx_lock(&sc->hq_mtx);
	set = *lease_set;
	uid = *lease_uid;
	strlcpy(jail, lease_jail, MIN(sizeof(jail), jail_sz));
	mtx_unlock(&sc->hq_mtx);

	if (!set)
		return (allow_host_priv_when_unset ?
		    priv_check(curthread, PRIV_DRIVER) : EPERM);
	if (pr == &prison0 || cr->cr_uid != uid || cr->cr_ruid != uid)
		return (EPERM);
	prison_lock(pr);
	match = (pr->pr_state == PRISON_STATE_ALIVE &&
	    strcmp(pr->pr_name, jail) == 0);
	prison_unlock(pr);
	return (match ? 0 : EPERM);
}

int
rdna2_fe_broker_lease_set(struct rdna2_softc *sc)
{
	int set;

	mtx_lock(&sc->hq_mtx);
	set = sc->broker_lease_set;
	mtx_unlock(&sc->hq_mtx);
	return (set);
}

int
rdna2_fe_broker_lease_check(struct rdna2_softc *sc)
{
	return (rdna2_fe_lease_check_cur(sc, &sc->broker_lease_set,
	    &sc->broker_lease_uid, sc->broker_lease_jail,
	    sizeof(sc->broker_lease_jail), 1));
}

int
rdna2_fe_compositor_lease_check_cur(struct rdna2_softc *sc)
{
	return (rdna2_fe_lease_check_cur(sc, &sc->compositor_lease_set,
	    &sc->compositor_lease_uid, sc->compositor_lease_jail,
	    sizeof(sc->compositor_lease_jail), 0));
}

int
rdna2_fe_compositor_lease_check_target(struct rdna2_softc *sc,
    int32_t jail_id, uint32_t owner_uid)
{
	char jail[MAXHOSTNAMELEN];
	struct prison *pr;
	uid_t uid;
	int set, match = 0;

	if (jail_id <= 0)
		return (EPERM);
	mtx_lock(&sc->hq_mtx);
	set = sc->compositor_lease_set;
	uid = sc->compositor_lease_uid;
	strlcpy(jail, sc->compositor_lease_jail, sizeof(jail));
	mtx_unlock(&sc->hq_mtx);

	if (!set || owner_uid != (uint32_t)uid)
		return (EPERM);
	sx_slock(&allprison_lock);
	pr = prison_find_child(&prison0, jail_id);
	if (pr != NULL) {
		match = (pr->pr_state == PRISON_STATE_ALIVE &&
		    strcmp(pr->pr_name, jail) == 0);
		prison_unlock(pr);
	}
	sx_sunlock(&allprison_lock);
	return (match ? 0 : EPERM);
}

int
rdna2_fe_is_compositor_jail(struct rdna2_softc *sc, int32_t jail_id)
{
	char jail[MAXHOSTNAMELEN];
	struct prison *pr;
	int set, match = 0;

	if (jail_id <= 0)
		return (0);
	mtx_lock(&sc->hq_mtx);
	set = sc->compositor_lease_set;
	strlcpy(jail, sc->compositor_lease_jail, sizeof(jail));
	mtx_unlock(&sc->hq_mtx);

	if (!set)
		return (0);
	sx_slock(&allprison_lock);
	pr = prison_find_child(&prison0, jail_id);
	if (pr != NULL) {
		match = (strcmp(pr->pr_name, jail) == 0);
		prison_unlock(pr);
	}
	sx_sunlock(&allprison_lock);
	return (match ? 1 : 0);
}

uint64_t
rdna2_fe_monotonic_ns(void)
{
	struct timespec ts;

	getnanouptime(&ts);
	return ((uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec);
}

uint64_t
rdna2_fe_ban_until_ns(struct rdna2_softc *sc, int32_t jail, uint32_t uid)
{
	uint64_t out;

	mtx_lock(&sc->hq_mtx);
	out = rdna2_ban_until_ns(sc, jail, uid);
	mtx_unlock(&sc->hq_mtx);
	return (out);
}

int
rdna2_fe_resp_lease_acquire(struct rdna2_softc *sc, uint64_t lease_id,
    uint32_t ttl_ms)
{
	if (ttl_ms < ATRIUM_GPU_RESP_LEASE_MIN_MS ||
	    ttl_ms > ATRIUM_GPU_RESP_LEASE_MAX_MS)
		return (EINVAL);
	mtx_lock(&sc->hq_mtx);
	sc->resp_lease_id = lease_id;
	sc->resp_lease_until = sbinuptime() + (sbintime_t)ttl_ms * SBT_1MS;
	mtx_unlock(&sc->hq_mtx);
	return (0);
}

void
rdna2_fe_resp_lease_release(struct rdna2_softc *sc, uint64_t lease_id)
{
	mtx_lock(&sc->hq_mtx);
	if (sc->resp_lease_id == lease_id) {
		sc->resp_lease_id = 0;
		sc->resp_lease_until = 0;
	}
	mtx_unlock(&sc->hq_mtx);
}

bool
rdna2_fe_banned(struct rdna2_softc *sc, int32_t jail, uint32_t uid,
    bool mint)
{
	bool b;

	mtx_lock(&sc->hq_mtx);
	b = rdna2_banned(sc, jail, uid) || (mint && rdna2_mint_paused(sc));
	mtx_unlock(&sc->hq_mtx);
	return (b);
}

int
rdna2_fe_caller_opened_rw(void)
{
	struct file *fp = curthread->td_fpop;

	return (fp != NULL && (fp->f_flag & FWRITE) != 0 &&
	    fp->f_cred->cr_ruid == curthread->td_ucred->cr_ruid);
}

/* The current thread's real uid. */
uint32_t
rdna2_fe_cur_ruid(void)
{
	return (curthread->td_ucred->cr_ruid);
}

/* The id of the current thread's jail; 0 outside every jail. */
int32_t
rdna2_fe_cur_jail(void)
{
	return (curthread->td_ucred->cr_prison->pr_id);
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

/*
 * A BO's backing: `npages` system pages, each its own contigmalloc page.
 * `refs` is the one owner's (the Rust Backing, or a kernel user such as
 * the GL2 self-test); CPU mappings hold the Rust owner, not this count.
 */
struct rdna2_fe_bo {
	struct rdna2_softc *sc;
	struct rdna2_fe_bo *batch_next;	/* on sc->gl2_batch */
	u_int	gpu;		/* 1 once a GPU VM has mapped its pages */
	size_t	npages;
	u_int	refs;
	void	*kva[];
};

void *
rdna2_fe_bo_new(struct rdna2_softc *sc, size_t npages)
{
	struct rdna2_fe_bo *bo;
	size_t i;

	if (npages == 0 || npages > RDNA2_FE_BO_MAX_PAGES)
		return (NULL);
	/*
	 * Pages parked for a flush are no one's charge any more; while too
	 * many wait (a recovery is due or running), new BOs are refused
	 * rather than the parked set growing without bound.
	 */
	if (atomic_load_acq_long(&sc->gl2_parked_pages) >= RDNA2_GL2_PARKED_MAX)
		return (NULL);
	bo = malloc(sizeof(*bo) + npages * sizeof(void *), M_RDNA2FE,
	    M_WAITOK | M_ZERO);
	bo->sc = sc;
	bo->npages = npages;
	refcount_init(&bo->refs, 1);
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

static void	fe_bo_release(struct rdna2_fe_bo *bo);
static size_t	fe_bo_pages(const struct rdna2_fe_bo *bo);

/*
 * Make GL2 forget everything up to now: wait until a GL2 write-back and
 * invalidate that started after this call has finished (one running for
 * someone else that started earlier does not count), starting one if none
 * is running. Concurrent callers share flushes. A recovery that succeeds
 * meanwhile counts too (it ends with its own flush, gpu_resets_ok), and so
 * does the device going dead (bus mastering is off by then).
 *
 * EAGAIN too while a TLB flush has failed and no reset has completed since
 * (hub_wedged): the hub may still hold translations of any page freed now.
 *
 * Never waits for a recovery: recoveries need vm_sx and reset_sx, which
 * callers may hold. EAGAIN when no flush can run now (a reset in
 * progress) or one timed out on a live KIQ, which asks for a recovery;
 * the caller parks its pages (fe_gl2_park).
 */
static int
fe_gl2_sync(struct rdna2_softc *sc)
{
	u_int want, my, r0;
	int err, deadline;

	mtx_lock(&sc->gl2_mtx);
	r0 = atomic_load_acq_int(&sc->gpu_resets_ok);
	want = sc->gl2_started + 1;
	/* Waiting on another caller's flush is bounded too (each flush is). */
	deadline = ticks + 5 * hz;
	for (;;) {
		if ((int)(sc->gl2_done - want) >= 0 ||
		    atomic_load_acq_int(&sc->gpu_resets_ok) != r0 ||
		    sc->gpu_dead) {
			mtx_unlock(&sc->gl2_mtx);
			return (0);
		}
		if (sc->hub_wedged) {
			mtx_unlock(&sc->gl2_mtx);
			return (EAGAIN);
		}
		if (sc->gl2_busy) {
			if (ticks - deadline >= 0) {
				mtx_unlock(&sc->gl2_mtx);
				device_printf(sc->dev, "fe: gave up waiting 5 s "
				    "for another GL2 flush; the pages are parked\n");
				return (EAGAIN);
			}
			msleep(&sc->gl2_done, &sc->gl2_mtx, 0, "rdna2gl2",
			    hz / 10);
			continue;
		}
		sc->gl2_busy = true;
		my = ++sc->gl2_started;
		mtx_unlock(&sc->gl2_mtx);
		err = rdna2_gl2_flush_once(sc, false);
		mtx_lock(&sc->gl2_mtx);
		sc->gl2_busy = false;
		if (err == 0)
			sc->gl2_done = my;
		wakeup(&sc->gl2_done);
		if (err == 0 || atomic_load_acq_int(&sc->gpu_resets_ok) != r0 ||
		    sc->gpu_dead)
			continue;
		mtx_unlock(&sc->gl2_mtx);
		if (err == ETIMEDOUT && !sc->recovering) {
			device_printf(sc->dev, "fe: a GL2 flush timed out; "
			    "asking for a GPU reset, charged to no one\n");
			mtx_lock(&sc->hq_mtx);
			sc->recover_anon = true;
			mtx_unlock(&sc->hq_mtx);
			atomic_store_rel_int(&sc->recover_req, 1);
			rdna2_fe_kick(sc, 0);
		}
		return (EAGAIN);
	}
}

/* For rdna2_gl2test.c: as a free does. */
int
rdna2_fe_gl2_sync(struct rdna2_softc *sc)
{
	return (fe_gl2_sync(sc));
}

/*
 * BOs that could not be flushed now wait, still out of the system and
 * still counted as client objects, for the next good flush: fe_task's
 * (fe_gl2_drain), a successful recovery's, or the device going dead with
 * bus mastering off. Nothing gives up the device for them, and they are
 * bounded by what clients had allocated.
 */
static void
fe_gl2_park(struct rdna2_softc *sc, struct rdna2_fe_bo *list)
{
	struct rdna2_fe_bo *bo, *last = NULL;
	size_t n = 0;

	for (bo = list; bo != NULL; bo = bo->batch_next) {
		n += fe_bo_pages(bo);
		last = bo;
	}
	if (last == NULL)
		return;
	mtx_lock(&sc->gl2_mtx);
	last->batch_next = sc->gl2_parked;
	sc->gl2_parked = list;
	atomic_add_long(&sc->gl2_parked_pages, n);
	mtx_unlock(&sc->gl2_mtx);
}

/*
 * Free the parked BOs: `flushed` says a GL2 flush (a recovery's, or the
 * device's death) came after every one of them was parked.
 */
void
rdna2_fe_gl2_unpark(struct rdna2_softc *sc, bool flushed)
{
	struct rdna2_fe_bo *list, *bo;

	if (!flushed)
		return;
	mtx_lock(&sc->gl2_mtx);
	list = sc->gl2_parked;
	sc->gl2_parked = NULL;
	atomic_store_rel_long(&sc->gl2_parked_pages, 0);
	mtx_unlock(&sc->gl2_mtx);
	while ((bo = list) != NULL) {
		list = bo->batch_next;
		fe_bo_release(bo);
	}
}

/* From fe_task: parked BOs go back after a flush, once one can run. */
static void
fe_gl2_drain(struct rdna2_softc *sc)
{
	struct rdna2_fe_bo *list;

	mtx_lock(&sc->gl2_mtx);
	list = sc->gl2_parked;
	sc->gl2_parked = NULL;
	atomic_store_rel_long(&sc->gl2_parked_pages, 0);
	mtx_unlock(&sc->gl2_mtx);
	if (list == NULL)
		return;
	if (fe_gl2_sync(sc) != 0) {
		fe_gl2_park(sc, list);
		return;
	}
	while (list != NULL) {
		struct rdna2_fe_bo *bo = list;

		list = bo->batch_next;
		fe_bo_release(bo);
	}
}

static void
fe_bo_release(struct rdna2_fe_bo *bo)
{
	size_t i;

	for (i = 0; i < bo->npages; i++)
		if (bo->kva[i] != NULL)
			contigfree(bo->kva[i], PAGE_SIZE, M_RDNA2FE);
	free(bo, M_RDNA2FE);
}

static size_t
fe_bo_pages(const struct rdna2_fe_bo *bo)
{
	size_t i, n = 0;

	for (i = 0; i < bo->npages; i++)
		n += bo->kva[i] != NULL;
	return (n);
}

/*
 * The pages of a BO a GPU VM has mapped go back to the system only after
 * a GL2 write-back and invalidate (fe_gl2_sync): a queue stopped by a
 * ban, a reset or an exit never ran its closing RELEASE_MEM, and a line of
 * it left in GL2 could be written into the page after its next owner has
 * it. By the time the last reference drops every GPU binding of the BO is
 * unmapped and its TLB flushed (bindings and busy VMs hold references,
 * fe/vm.rs), so a flush started now sees every line the BO will ever have.
 * In a free batch (rdna2_fe_free_batch) the BO waits for the batch's one
 * flush instead.
 */
static void
fe_bo_destroy(struct rdna2_fe_bo *bo)
{
	struct rdna2_softc *sc = bo->sc;

	if (!atomic_load_acq_int(&bo->gpu) || fe_bo_pages(bo) == 0 ||
	    (sc->inject & RDNA2_INJECT_NO_CACHE) != 0) {
		fe_bo_release(bo);
		return;
	}
	mtx_lock(&sc->gl2_mtx);
	if (sc->gl2_batch_td == curthread) {
		bo->batch_next = sc->gl2_batch;
		sc->gl2_batch = bo;
		mtx_unlock(&sc->gl2_mtx);
		return;
	}
	mtx_unlock(&sc->gl2_mtx);
	if (fe_gl2_sync(sc) != 0) {
		bo->batch_next = NULL;
		fe_gl2_park(sc, bo);
		return;
	}
	fe_bo_release(bo);
}

/*
 * A free batch (fe/vm.rs, around freeing a VM's deferred pages): between
 * begin (1) and end (0), BOs this thread frees wait on gl2_batch, and end
 * frees them all after one flush. Begin returns 1 when it opened the batch
 * (then end with 0), 0 when another thread holds it (then pass -1, a
 * no-op; this thread's BOs flush one by one). The pages stay
 * charged to nobody between the owner's drop and end, within this one
 * call.
 */
int
rdna2_fe_free_batch(struct rdna2_softc *sc, int begin)
{
	struct rdna2_fe_bo *list, *bo;

	if (begin < 0)
		return (0);
	mtx_lock(&sc->gl2_mtx);
	if (begin) {
		if (sc->gl2_batch_td != NULL) {
			mtx_unlock(&sc->gl2_mtx);
			return (0);
		}
		sc->gl2_batch_td = curthread;
		mtx_unlock(&sc->gl2_mtx);
		return (1);
	}
	KASSERT(sc->gl2_batch_td == curthread, ("rdna2 free batch"));
	list = sc->gl2_batch;
	sc->gl2_batch = NULL;
	sc->gl2_batch_td = NULL;
	mtx_unlock(&sc->gl2_mtx);
	if (list == NULL)
		return (0);
	if (fe_gl2_sync(sc) != 0) {
		fe_gl2_park(sc, list);
		return (0);
	}
	while ((bo = list) != NULL) {
		list = bo->batch_next;
		fe_bo_release(bo);
	}
	return (0);
}

/*
 * The Rust owner's reference (fe/vm.rs `Backing`). Every CPU mapping holds
 * that owner through its pager (struct fe_bo_map below), so this runs only
 * once no fd, VM and mapping is left, and the pages' charge lasts as long
 * as they do.
 */
void
rdna2_fe_bo_free(void *p)
{
	struct rdna2_fe_bo *bo = p;

	if (refcount_release(&bo->refs))
		fe_bo_destroy(bo);
}

/*
 * CPU mappings of a BO: a device pager whose faults hand out fake pages
 * for the BO's physical pages (as old_dev_pager_fault does), with the
 * memory attribute the pages already have. Each mmap gets its own pager
 * object, whose handle holds one reference on the Rust owner (`keep`, an
 * Arc of the BO's Backing), dropped by the pager's destructor at the last
 * unmap. While a mapping lives, so do the pages and their charge.
 */
struct fe_bo_map {
	struct rdna2_fe_bo *bo;
	void	*keep;
};

static int
fe_bo_pg_ctor(void *handle __unused, vm_ooffset_t size __unused,
    vm_prot_t prot __unused, vm_ooffset_t foff __unused,
    struct ucred *cred __unused, u_short *color)
{
	*color = 0;
	return (0);
}

static void
fe_bo_pg_dtor(void *handle)
{
	struct fe_bo_map *m = handle;

	/* The last keep frees the BO's pages, which may sleep. */
	WITNESS_WARN(WARN_GIANTOK | WARN_SLEEPOK, NULL, "fe_bo_pg_dtor");
	rdna2_rs_keep_drop(m->keep);
	free(m, M_RDNA2FE);
}

static int
fe_bo_pg_fault(vm_object_t obj, vm_ooffset_t offset, int prot __unused,
    vm_page_t *mres)
{
	struct fe_bo_map *map = obj->handle;
	struct rdna2_fe_bo *bo = map->bo;
	vm_pindex_t pidx = OFF_TO_IDX(offset);
	vm_paddr_t pa;
	vm_memattr_t ma;
	vm_page_t m, page;

	if (offset < 0 || pidx >= (vm_pindex_t)bo->npages)
		return (VM_PAGER_FAIL);
	pa = vtophys(bo->kva[pidx]);
	m = PHYS_TO_VM_PAGE(pa);
	ma = m != NULL ? pmap_page_get_memattr(m) : VM_MEMATTR_DEFAULT;
	if (((*mres)->flags & PG_FICTITIOUS) != 0) {
		page = *mres;
		vm_page_updatefake(page, pa, ma);
	} else {
		VM_OBJECT_WUNLOCK(obj);
		page = vm_page_getfake(pa, ma);
		VM_OBJECT_WLOCK(obj);
		vm_page_replace(page, obj, (*mres)->pindex, *mres);
		*mres = page;
	}
	vm_page_valid(page);
	return (VM_PAGER_OK);
}

static struct cdev_pager_ops fe_bo_pager_ops = {
	.cdev_pg_ctor =	fe_bo_pg_ctor,
	.cdev_pg_dtor =	fe_bo_pg_dtor,
	.cdev_pg_fault = fe_bo_pg_fault,
};

/*
 * fo_mmap of a BO, share or map fd: shared, page-aligned, within the BO,
 * never executable, and at most what `maxprot` (the fd's own limit, with
 * the caller's capability limit) allows. `keep` is the caller's reference
 * on the BO's owner: this call owns it from here and drops it on failure.
 */
int
rdna2_fe_bo_mmap(void *p, void *keep, void *map, void *addr, size_t size,
    int prot, int maxprot_in, int flags, int64_t foff, void *td)
{
	struct rdna2_fe_bo *bo = p;
	struct thread *t = td;
	struct fe_bo_map *m;
	vm_prot_t maxprot = (VM_PROT_READ | VM_PROT_WRITE) & maxprot_in;
	uint64_t bytes = (uint64_t)bo->npages * PAGE_SIZE;
	vm_object_t obj;
	int err;

	if ((flags & MAP_SHARED) == 0 || (prot & ~maxprot) != 0) {
		rdna2_rs_keep_drop(keep);
		return (EACCES);
	}
	if (foff < 0 || size == 0 || (foff & PAGE_MASK) != 0 ||
	    (size & PAGE_MASK) != 0 || (uint64_t)foff > bytes ||
	    (uint64_t)size > bytes - (uint64_t)foff) {
		rdna2_rs_keep_drop(keep);
		return (EINVAL);
	}
	m = malloc(sizeof(*m), M_RDNA2FE, M_WAITOK);
	m->bo = bo;
	m->keep = keep;
	obj = cdev_pager_allocate(m, OBJT_DEVICE, &fe_bo_pager_ops, bytes,
	    maxprot, 0, t->td_ucred);
	if (obj == NULL) {
		rdna2_rs_keep_drop(keep);
		free(m, M_RDNA2FE);
		return (ENOMEM);
	}
	/* From here the object owns `m`; its destructor frees both. */
	err = vm_mmap_object(map, addr, size, prot, maxprot, flags, obj, foff,
	    FALSE, t);
	if (err != 0)
		vm_object_deallocate(obj);
	return (err);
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
static void *
fe_vm_new(struct rdna2_softc *sc, int *err)
{
	struct rdna2_vm *vm;

	vm = malloc(sizeof(*vm), M_RDNA2FE, M_WAITOK | M_ZERO);
	sx_xlock(&sc->vm_sx);
	/* The copy-queue IB windows (RDNA2_FE_CQ_VA) lie below the arena. */
	*err = rdna2_vm_create(sc, vm, RDNA2_FE_VA_BASE + RDNA2_FE_VA_SIZE);
	if (*err != 0 && vm->vmid != 0)
		rdna2_vm_destroy(sc, vm);
	sx_xunlock(&sc->vm_sx);
	if (*err != 0) {
		free(vm, M_RDNA2FE);
		return (NULL);
	}
	return (vm);
}

/*
 * The VM's table pages go back to the pool, then a GL2 flush: a
 * precaution, not a rule isolation rests on (a stale PTE line can only
 * name a page whose BO still waits on its own free flush). After vm_sx is
 * let go, since a recovery needs it; a flush that cannot run is only
 * logged, never a reason to give the device up.
 */
static void
fe_vm_free(struct rdna2_softc *sc, void *vm)
{
	sx_xlock(&sc->vm_sx);
	rdna2_vm_destroy(sc, vm);
	sx_xunlock(&sc->vm_sx);
	if ((sc->inject & RDNA2_INJECT_NO_CACHE) == 0 && !sc->gpu_dead &&
	    fe_gl2_sync(sc) != 0)
		device_printf(sc->dev, "fe: no GL2 flush after freeing a VM's "
		    "tables (a reset is due or running)\n");
	free(vm, M_RDNA2FE);
}

u_int
rdna2_fe_vm_vmid(void *vm)
{
	return (((struct rdna2_vm *)vm)->vmid);
}

/* Map (pa != 0) or unmap (pa == 0) `n` pages of a BO from `va`, then flush. */
static int
fe_vm_map_bo(struct rdna2_softc *sc, void *vm, uint64_t va, void *bo,
    size_t n, uint64_t prot)
{
	size_t i;
	int err = 0;

	if (bo != NULL)
		atomic_store_rel_int(&((struct rdna2_fe_bo *)bo)->gpu, 1);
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

static void	fe_q_free(struct rdna2_softc *sc, void *p);
static void	fe_cq_free(struct rdna2_softc *sc, void *p);
static void	fe_cq_stop(struct rdna2_softc *sc, void *p, bool charge);

/*
 * Queues: one HQD each, from MEC1's free slots (pipe 0 queue 0 is the
 * KIQ's), or the graphics queue.
 */
/*
 * Whom a reset this queue causes is charged to. Set once the HQD is made
 * (creating it clears the queue) and before any work is submitted to it.
 */
static void
fe_q_made(struct rdna2_softc *sc, struct rdna2_hq *q, u_int vmid,
    int32_t blame, uint32_t uid)
{
	mtx_lock(&sc->hq_mtx);
	q->vmid = vmid;
	q->blame = blame;
	q->blame_uid = uid;
	mtx_unlock(&sc->hq_mtx);
}

/*
 * --- virtual graphics queues (sc->turns, or sc->gq_share) ---
 *
 * With either on, a client's graphics queue is a virtual queue on one
 * kernel ring (sc->gq_ring, the graphics HQD rdna2_hq_create_gfx makes),
 * made for the first client and kept until detach. Each submission ends with
 * the queue's own fence, then the ring's, so a virtual queue has its own
 * numbers and dead ranges and reads like a hardware queue; only its room, read
 * pointer and report are the ring's.
 * docs/design/rdna2-shared-gfx-queue.md §9.8.
 */
#define VQ_CLOSE_MS	1000	/* a closing client's work may finish */
#define VQ_KILL_MS	200	/* after its waves are killed */
#define VQ_KILL_STEP_MS	20	/* and killed again this often */

/* Stop and free the ring, if there is one: no virtual queue is on it. */
static void
fe_vq_ring_free(struct rdna2_softc *sc)
{
	struct rdna2_hq_own *own;
	struct rdna2_hq *r;

	mtx_lock(&sc->hq_mtx);
	r = sc->gq_ring;
	sc->gq_ring = NULL;
	KASSERT(r == NULL || sc->gq_vslots == 0, ("rdna2: the shared ring "
	    "freed under clients (%#x)", sc->gq_vslots));
	mtx_unlock(&sc->hq_mtx);
	if (r == NULL)
		return;
	rdna2_hq_stop(sc, r);
	rdna2_hq_free(r);
	/* hq_mark_bad reads ->own under hq_mtx: unhook it there first. */
	mtx_lock(&sc->hq_mtx);
	own = r->own;
	r->own = NULL;
	mtx_unlock(&sc->hq_mtx);
	free(own, M_RDNA2FE);
	free(r, M_RDNA2FE);
}

/* The ring, made if there is none; gq_making set by the caller. */
static int
fe_vq_ring_make(struct rdna2_softc *sc)
{
	struct rdna2_hq_own *own;
	struct rdna2_hq *r;
	int err;

	r = malloc(sizeof(*r), M_RDNA2FE, M_WAITOK | M_ZERO);
	own = malloc(RDNA2_HQ_OWN * sizeof(*own), M_RDNA2FE, M_WAITOK | M_ZERO);
	if ((err = rdna2_hq_create_gfx(sc, r)) != 0) {
		free(own, M_RDNA2FE);
		free(r, M_RDNA2FE);
		return (err);
	}
	/*
	 * blame 0: the ring is no one client's; a hang is charged to the
	 * owner of its oldest submission that did not land (r->own).
	 */
	mtx_lock(&sc->hq_mtx);
	r->own = own;
	sc->gq_ring = r;
	sc->gq_valid = false;
	sc->gq_blame = 0;
	mtx_unlock(&sc->hq_mtx);
	return (0);
}

static int
fe_vq_new(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	u_int i;
	int err = 0;

	if (sc->switch_dw == 0)
		return (EIO);	/* no switch sequence: nobody shares the ring */
	mtx_lock(&sc->hq_mtx);
	while (sc->gq_making)
		(void)mtx_sleep(&sc->gq_making, &sc->hq_mtx, 0, "rdna2vq", 0);
	/* One a GPU reset lost is made again once its last client is gone. */
	if (sc->gq_ring == NULL || (!sc->gq_ring->live && !sc->gq_bad &&
	    sc->gq_vslots == 0)) {
		sc->gq_making = true;
		mtx_unlock(&sc->hq_mtx);
		fe_vq_ring_free(sc);
		err = fe_vq_ring_make(sc);
		mtx_lock(&sc->hq_mtx);
		sc->gq_making = false;
		wakeup(&sc->gq_making);
	}
	for (i = 0; i < RDNA2_VQ_N; i++)
		if ((sc->gq_vslots & 1u << i) == 0)
			break;
	if (err == 0 && !sc->gq_ring->live)
		err = EIO;
	/* With turns the last is the compositor's, as RDNA2_NODE_SLOT is. */
	if (err == 0 && (i == RDNA2_VQ_N || (sc->turns && i == RDNA2_VQ_N - 1 &&
	    q->owner_kind != RDNA2_FE_EXCL_NODE)))
		err = EBUSY;
	if (err != 0) {
		mtx_unlock(&sc->hq_mtx);
		return (err);
	}
	sc->gq_vslots |= 1u << i;	/* the ring stays from here on */
	q->ring = sc->gq_ring;
	mtx_unlock(&sc->hq_mtx);
	err = rdna2_vq_page(sc, q, RDNA2_HQ_SLOTS + i);
	mtx_lock(&sc->hq_mtx);
	if (err == 0 && !q->ring->live)
		err = EIO;
	if (err != 0) {
		sc->gq_vslots &= ~(1u << i);
		q->ring = NULL;
	} else {
		q->gfx = true;
		q->live = true;
		sc->hq_live[q->slot] = q;
	}
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

/*
 * Is `seq` finished within `ms`: landed, or dropped by a GPU reset (its
 * fence never lands then, rdna2_hq_restore)?
 */
static bool
fe_vq_wait(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq,
    u_int ms)
{
	return (rdna2_hq_dropped(sc, q, seq) ||
	    rdna2_hq_wait(sc, q, seq, ms) == 0);
}

/*
 * Kill the VMID's waves until `seq` is finished, for VQ_KILL_MS at most: one
 * SQ_CMD reaches the waves there are, and the CP may start more of the same
 * job after it (amdgpu_ring_soft_recovery repeats it too). Work of the VMID
 * behind `seq` can be hit only if seq lands between the check and the command;
 * the kill marks it failed then (hq_kill_mark).
 */
static bool
fe_vq_kill(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	u_int n;

	for (n = 1; n <= VQ_KILL_MS / VQ_KILL_STEP_MS; n++) {
		rdna2_hq_kill_vmid(sc, q->vmid);
		if (fe_vq_wait(sc, q, seq, VQ_KILL_STEP_MS)) {
			device_printf(sc->dev, "fe: VMID %u's work ended after "
			    "%u kill(s)\n", q->vmid, n);
			return (true);
		}
	}
	return (false);
}

/*
 * A closing queue's newest work: true when it finished within VQ_CLOSE_MS. Not
 * waited for past the turn's limit while another account waits behind it
 * (rdna2_turn_check marks the queue), or closing would buy a longer turn.
 */
static bool
fe_vq_drain(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	const int end = ticks + MAX(1, VQ_CLOSE_MS * hz / 1000);

	while (!fe_vq_wait(sc, q, seq, VQ_KILL_STEP_MS)) {
		if (ticks - end >= 0)
			return (false);
		if (rdna2_fe_q_overrun(sc, q)) {
			mtx_lock(&sc->hq_mtx);
			sc->turn_close_overruns++;
			mtx_unlock(&sc->hq_mtx);
			return (false);
		}
	}
	return (true);
}

/* Killed after a VM fault: the next job must not meet that fault. hq_mtx. */
static void
fe_vq_unlatch(struct rdna2_softc *sc, const struct rdna2_hq *q)
{
	if ((sc->turn_test & RDNA2_TURN_TEST_LATCH) == 0)
		rdna2_hq_fault_unlatch(sc, q->vmid);
}

/*
 * Stop a virtual queue: its newest work lands (fe_vq_drain), else its
 * VMID's waves are killed and the ring must move on (VQ_KILL_MS), else the
 * ring is stuck and a GPU reset is owed. The ring runs on. Not live: the
 * device is dead, or the ring did not take after a GPU reset.
 */
static void
fe_vq_stop(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t seq, fence = 0;
	bool killed = false, live, owed = false, ran, beside = false;

	mtx_lock(&sc->hq_mtx);
	if (q->ended) {
		mtx_unlock(&sc->hq_mtx);
		return;
	}
	live = q->live;
	seq = q->seq;
	mtx_unlock(&sc->hq_mtx);
	if (live && !fe_vq_drain(sc, q, seq)) {
		fence = rdna2_hq_landed(q);	/* before the kill */
		mtx_lock(&sc->hq_mtx);
		beside = rdna2_turn_beside(sc, q);
		mtx_unlock(&sc->hq_mtx);
		killed = true;
		if (q->blame != 0 &&
		    (sc->turn_test & RDNA2_TURN_TEST_STUCK) != 0) {
			sc->turn_test &= ~RDNA2_TURN_TEST_STUCK;
			device_printf(sc->dev, "fe: turns_test: this close "
			    "leaves the waves\n");
			ran = fe_vq_wait(sc, q, seq, VQ_KILL_MS);
		} else
			ran = fe_vq_kill(sc, q, seq);
		if (!ran) {
			device_printf(sc->dev, "fe: VMID %u closed with work "
			    "the shared graphics ring will not finish\n",
			    q->vmid);
			owed = rdna2_hq_reset(sc, q->ring) != 0;
		}
	}
	if (killed && (sc->inject & RDNA2_INJECT_DEAD_LATE) != 0)
		fence = rdna2_hq_landed(q);	/* the old order */
	mtx_lock(&sc->hq_mtx);
	if (killed && !owed) {	/* a reset owed is charged by hq_mark_bad */
		rdna2_kill_note(sc, q, beside);
		fe_vq_unlatch(sc, q);
	}
	q->live = false;
	if (sc->hq_live[q->slot] == q)
		sc->hq_live[q->slot] = NULL;
	rdna2_hq_end(q, killed ? fence : rdna2_hq_landed(q));
	mtx_unlock(&sc->hq_mtx);
}

/*
 * A virtual queue's hang: its VMID's waves are killed. If the ring then
 * moves past its work, only this client lost anything; else every client's
 * work on it that had not landed is lost, and the GPU reset it needs is
 * charged to the owner of the ring's oldest submission that did not land
 * (rdna2_hq.c hq_mark_bad).
 */
static int
fe_vq_reset(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t seq;

	mtx_lock(&sc->hq_mtx);
	seq = q->seq;
	mtx_unlock(&sc->hq_mtx);
	if (!q->ring->live)
		return (ENXIO);
	if (fe_vq_kill(sc, q, seq)) {
		mtx_lock(&sc->hq_mtx);
		fe_vq_unlatch(sc, q);
		mtx_unlock(&sc->hq_mtx);
		return (0);
	}
	return (rdna2_hq_reset(sc, q->ring));
}

/*
 * The shader cores belong to one owner at a time (sc->excl): a queue of
 * another owner waits for the holder's last queue to stop, up to
 * RDNA2_EXCL_WAIT_MS, then EUSERS. *handover: no client shader queue was
 * live, so the last owner's have all stopped (drained or their waves
 * killed) and the cleaner must run before this one does anything. With
 * excl off (root, a diagnostic), owners share and leftovers may cross.
 */
#define RDNA2_EXCL_WAIT_MS	3000
/* RDNA2_CLEAN_FAULTS_MAX failed cleans within the window. hq_mtx. */
static bool
fe_clean_limited(struct rdna2_softc *sc)
{
	u_int i;

	for (i = 0; i < nitems(sc->clean_fault_at); i++)
		if (!RDNA2_RECENT(sbinuptime(), sc->clean_fault_at[i],
		    RDNA2_CLEAN_WINDOW_S))
			return (false);
	return (true);
}

static int
fe_q_hold(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t kind,
    uint64_t owner, bool *handover)
{
	int waited;

	mtx_assert(&sc->hq_mtx, MA_NOTOWNED);
	mtx_lock(&sc->hq_mtx);
	/*
	 * A queue that would not stop left a GPU reset owed (hq_bad, gq_bad):
	 * its waves may still run, so no owner gets a queue until the reset
	 * is done and the cleaner can hold every slot.
	 */
	if (sc->hq_bad != 0 || sc->gq_bad) {
		mtx_unlock(&sc->hq_mtx);
		return (EBUSY);
	}
	/* With turns every owner may hold queues: rdna2_turn.c cleans. */
	if (sc->turns) {
		*handover = false;
		goto hold;
	}
	/*
	 * The wait holds reset_sx shared (FE_GATE): a reset owed meanwhile ends
	 * it at once, so a recovery waits for no more than one poll.
	 */
	for (waited = 0; sc->excl && sc->excl_n != 0 && (sc->excl_kind !=
	    kind || sc->excl_owner != owner) && sc->hq_bad == 0 &&
	    !sc->gq_bad && waited < RDNA2_EXCL_WAIT_MS; waited += 20)
		(void)mtx_sleep(&sc->excl_n, &sc->hq_mtx, 0, "rdna2ex",
		    MAX(1, hz / 50));
	if (sc->hq_bad != 0 || sc->gq_bad) {
		mtx_unlock(&sc->hq_mtx);
		return (EBUSY);
	}
	/*
	 * A handover runs the cleaner and lets the queue in only if it lands;
	 * none is tried while a failed clean's reset is owed, or after too
	 * many failed cleans in the window.
	 */
	if (sc->excl_n == 0 && (sc->clean_reset || fe_clean_limited(sc))) {
		mtx_unlock(&sc->hq_mtx);
		return (EIO);
	}
	if (sc->excl && sc->excl_n != 0 && (sc->excl_kind != kind ||
	    sc->excl_owner != owner)) {
		mtx_unlock(&sc->hq_mtx);
		return (EUSERS);
	}
	*handover = sc->excl_n == 0;
	sc->excl_kind = kind;
	sc->excl_owner = owner;
hold:
	sc->excl_n++;
	q->owner_kind = kind;
	q->owner = owner;
	q->held = true;
	mtx_unlock(&sc->hq_mtx);
	return (0);
}

/* RDNA2_INJECT_QNEW_FAIL: the next queue's HQD is not made (one shot). */
static bool
fe_q_inject_fail(struct rdna2_softc *sc)
{
	bool fail;

	mtx_lock(&sc->hq_mtx);
	fail = (sc->inject & RDNA2_INJECT_QNEW_FAIL) != 0;
	atomic_clear_int(&sc->inject, RDNA2_INJECT_QNEW_FAIL);
	mtx_unlock(&sc->hq_mtx);
	if (fail)
		device_printf(sc->dev, "fe: inject: this queue is not made\n");
	return (fail);
}

/* Making the HQD clears the struct: the hold goes back on it. */
static void
fe_q_rehold(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t kind,
    uint64_t owner)
{
	mtx_lock(&sc->hq_mtx);
	q->owner_kind = kind;
	q->owner = owner;
	q->served = sc->turn_no;	/* a new account goes last, not first */
	q->held = true;
	mtx_unlock(&sc->hq_mtx);
}

static void
fe_q_release(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	mtx_lock(&sc->hq_mtx);
	if (q->held) {
		q->held = false;
		if (--sc->excl_n == 0)
			wakeup(&sc->excl_n);
		if (sc->turns)
			rdna2_turn_release(sc, q);
	}
	mtx_unlock(&sc->hq_mtx);
	if (sc->turns)
		rdna2_fe_kick(sc, 0);	/* whoever waited behind its work */
}

/*
 * After a handover: clean the cores from the new queue (its ring if
 * virtual), before the queue is blamed on anyone. The last owner's queues
 * all stopped cleanly (else a reset is owed and fe_q_hold said EBUSY), so
 * a clean that fails is the driver's fault: not charged to the new owner
 * (the queue's blame is still 0, so a stuck stop is anonymous), not on
 * the give-up count (recover_driver), and no handover until a reset.
 */
static int
fe_q_clean(struct rdna2_softc *sc, struct rdna2_hq *q, bool handover)
{
	u_int i, n;
	bool limited, said, unasked;
	int err;

	if (!handover)
		return (0);
	if ((err = rdna2_gds_retry(sc)) != 0)
		;	/* what the last owner left in GDS can be read: no one */
	else if (sc->turns)
		err = rdna2_clean_turn(sc);
	else if ((sc->inject & RDNA2_INJECT_CLEAN_ON_GQ) != 0 && (q->gfx ||
	    q->ring != NULL))
		err = rdna2_clean_run(sc, q->ring != NULL ? q->ring : q);
	else
		err = rdna2_clean_handover(sc);
	if (err == 0) {
		mtx_lock(&sc->hq_mtx);
		sc->clean_owed = false;
		for (i = 0; i < nitems(sc->clean_fault_at); i++)
			sc->clean_fault_at[i] = 0;
		mtx_unlock(&sc->hq_mtx);
		return (0);
	}
	if (err == EAGAIN) {
		/*
		 * A GPU reset was owed already: no fault. No kick, which would
		 * spin until the reset: its end, or fe_tick, tries again. Said
		 * once a reset.
		 */
		mtx_lock(&sc->hq_mtx);
		sc->clean_owed = true;
		/* Each of these brings the reset itself (rdna2_recover_needed). */
		unasked = sc->hq_bad == 0 && !sc->gq_bad && !sc->clean_reset &&
		    !sc->gpu_dead;
		said = sc->clean_refused_gen == sc->gpu_resets + 1;
		sc->clean_refused_gen = sc->gpu_resets + 1;
		mtx_unlock(&sc->hq_mtx);
		if (unasked)
			atomic_store_rel_int(&sc->recover_req, 1);
		if (!said)
			device_printf(sc->dev, "clean: refused, a GPU reset is "
			    "owed%s\n", unasked ? " (asked for now)" : "");
		return (EBUSY);
	}
	mtx_lock(&sc->hq_mtx);
	n = ++sc->clean_faults;
	for (i = nitems(sc->clean_fault_at) - 1; i > 0; i--)
		sc->clean_fault_at[i] = sc->clean_fault_at[i - 1];
	sc->clean_fault_at[0] = sbinuptime();
	limited = fe_clean_limited(sc);
	sc->clean_owed = true;
	sc->clean_reset = true;
	sc->recover_driver = true;
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "clean: FAILED (%d), a driver fault (%u since "
	    "attach): not charged to the new owner; no handover until a GPU "
	    "reset and a clean that lands%s\n", err, n, limited ?
	    "; 3 in 60 s, so none is tried for up to 60 s" : "");
	atomic_store_rel_int(&sc->recover_req, 1);
	rdna2_fe_kick(sc, 0);
	return (EIO);
}

/* rdna2_turn.c: clean the cores for the next owner's turn (no queue of it). */
int
rdna2_fe_handover(struct rdna2_softc *sc)
{
	return (fe_q_clean(sc, NULL, true));
}

bool
rdna2_fe_clean_limited(struct rdna2_softc *sc)
{
	return (fe_clean_limited(sc));
}

static void *
fe_q_new(struct rdna2_softc *sc, bool gfx, u_int vmid, int32_t blame,
    uint32_t uid, uint32_t kind, uint64_t owner, int *err)
{
	struct rdna2_hq *q;
	bool handover;
	u_int slot;

	q = malloc(sizeof(*q), M_RDNA2FE, M_WAITOK | M_ZERO);
	if ((*err = fe_q_hold(sc, q, kind, owner, &handover)) != 0) {
		free(q, M_RDNA2FE);
		return (NULL);
	}
	if (gfx) {
		if (!sc->gfx_offer)
			*err = EINVAL;
		else if (sc->turns || sc->gq_share)
			*err = fe_vq_new(sc, q);
		else
			*err = rdna2_hq_create_gfx(sc, q);
		fe_q_rehold(sc, q, kind, owner);
		if (*err != 0) {
			fe_q_release(sc, q);
			free(q, M_RDNA2FE);
			return (NULL);
		}
		if ((*err = fe_q_clean(sc, q, handover)) != 0) {
			fe_q_free(sc, q);
			return (NULL);
		}
		fe_q_made(sc, q, vmid, blame, uid);
		return (q);
	}
	mtx_lock(&sc->hq_mtx);
	/* A slot whose HQD would not stop (hq_bad) waits for the reset. */
	for (slot = 1; slot < RDNA2_HQ_PIPES * rdna2_hq_queues(sc); slot++)
		if (rdna2_hq_slot_ok(sc, slot) &&
		    ((sc->hq_slots | sc->hq_bad) & (1u << slot)) == 0 &&
		    !(sc->turns && slot == RDNA2_NODE_SLOT &&
		    kind != RDNA2_FE_EXCL_NODE))
			break;
	if (slot == RDNA2_HQ_PIPES * rdna2_hq_queues(sc)) {
		mtx_unlock(&sc->hq_mtx);
		fe_q_release(sc, q);
		free(q, M_RDNA2FE);
		*err = EBUSY;
		return (NULL);
	}
	sc->hq_slots |= 1u << slot;
	mtx_unlock(&sc->hq_mtx);
	/* Spread over the pipes: slot k is pipe k % 4, queue k / 4. */
	*err = fe_q_inject_fail(sc) ? EIO : rdna2_hq_create(sc, q,
	    slot % RDNA2_HQ_PIPES, slot / RDNA2_HQ_PIPES);
	fe_q_rehold(sc, q, kind, owner);
	if (*err != 0) {
		/*
		 * Refused before it named its slot (the inject, or a check
		 * before hq_create clears it): q still reads pipe 0 queue 0,
		 * the KIQ's, which fe_q_free would stop. Nothing was
		 * programmed, so give back the slot and the hold only.
		 */
		if (q->pipe != slot % RDNA2_HQ_PIPES ||
		    q->queue != slot / RDNA2_HQ_PIPES) {
			fe_q_release(sc, q);
			mtx_lock(&sc->hq_mtx);
			sc->hq_slots &= ~(1u << slot);
			mtx_unlock(&sc->hq_mtx);
			free(q, M_RDNA2FE);
		} else
			fe_q_free(sc, q);
		return (NULL);
	}
	if ((*err = fe_q_clean(sc, q, handover)) != 0) {
		fe_q_free(sc, q);
		return (NULL);
	}
	fe_q_made(sc, q, vmid, blame, uid);
	return (q);
}

/* Stopped: the MEC no longer runs it or writes its fence. */
static void
fe_q_stop(struct rdna2_softc *sc, void *q)
{
	rdna2_turn_drop(sc, q, true);
	if (((struct rdna2_hq *)q)->ring != NULL)
		fe_vq_stop(sc, q);
	else
		rdna2_hq_stop(sc, q);
}

static void
fe_q_free(struct rdna2_softc *sc, void *p)
{
	struct rdna2_hq *q = p;
	u_int slot = q->pipe + q->queue * RDNA2_HQ_PIPES;

	rdna2_turn_drop(sc, q, true);
	if (q->ring != NULL) {
		fe_vq_stop(sc, q);
		fe_q_release(sc, q);	/* its work landed or its waves are gone */
		rdna2_hq_free(q);
		mtx_lock(&sc->hq_mtx);
		sc->gq_vslots &= ~(1u << (q->slot - RDNA2_HQ_SLOTS));
		mtx_unlock(&sc->hq_mtx);
		free(q, M_RDNA2FE);
		return;
	}
	rdna2_hq_stop(sc, q);
	fe_q_release(sc, q);
	/* Stopped: the CP no longer reads its pages. */
	rdna2_hq_free(q);
	if (!q->gfx) {
		mtx_lock(&sc->hq_mtx);
		sc->hq_slots &= ~(1u << slot);
		mtx_unlock(&sc->hq_mtx);
	}
	free(q, M_RDNA2FE);
}

/*
 * One IB of `dw` dwords at `va` under `vmid`, then a fence. Before it the
 * kernel's ACQUIRE_MEM drops every cached line, whatever the IB asks for:
 * GL2 is shared by all VMIDs and tagged by physical address, so without it
 * the IB could read another client's data from a page since given to this
 * one, or miss what the CPU wrote since the last IB.
 */
int
rdna2_fe_q_put(struct rdna2_softc *sc, struct rdna2_hq *q, uint64_t va,
    uint32_t dw, u_int vmid, uint32_t *seq)
{
	uint32_t buf[ACQUIRE_MEM_DW + 4], *ib = buf;
	u_int n = nitems(buf);
	int err;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	/* A kill finds the VMID's queues by it (hq_kill_mark). */
	KASSERT(q->vmid == vmid, ("rdna2: VMID %u's work on VMID %u's queue",
	    vmid, q->vmid));
	rdna2_pkt_acquire_all(buf);
	if ((sc->inject & RDNA2_INJECT_NO_CACHE) != 0) {
		ib += ACQUIRE_MEM_DW;	/* the negative control: none */
		n -= ACQUIRE_MEM_DW;
	}
	rdna2_pkt_ib(buf + ACQUIRE_MEM_DW, va, dw, vmid);
	/* The ME's INDIRECT_BUFFER has no VALID bit (gfx_v10_0_ring_emit_ib_gfx). */
	if (q->gfx)
		buf[ACQUIRE_MEM_DW + 3] &= ~INDIRECT_BUFFER_VALID;
	/* A test: the client's IB goes to the constant engine instead. */
	if (q->gfx && (sc->turn_test & RDNA2_TURN_TEST_CE_IB) != 0)
		buf[ACQUIRE_MEM_DW] = PACKET3(PACKET3_INDIRECT_BUFFER_CNST, 2);
	q->ran_gen = sc->gpu_resets + 1;
	if (q->ring != NULL) {
		if (!q->live)
			return (EIO);
		if ((err = rdna2_switch_put(sc, q)) != 0)
			return (err);
		return (rdna2_hq_submit_locked(sc, q->ring, ib, n, seq, q));
	}
	return (rdna2_hq_submit_locked(sc, q, ib, n, seq, NULL));
}

static int
fe_q_submit(struct rdna2_softc *sc, void *q, uint64_t va, u_int dw,
    u_int vmid, uint32_t *seq)
{
	int err;

	if (sc->turns)
		return (rdna2_turn_submit(sc, q, va, dw, vmid, seq));
	mtx_lock(&sc->hq_mtx);
	err = rdna2_fe_q_put(sc, q, va, dw, vmid, seq);
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

static int
fe_q_reset(struct rdna2_softc *sc, void *q)
{
	if (((struct rdna2_hq *)q)->ring != NULL)
		return (fe_vq_reset(sc, q));
	return (rdna2_hq_reset(sc, q));
}

/* The queue an rptr or report is read from: a virtual queue's ring. */
static struct rdna2_hq *
fe_q_hw(void *q)
{
	struct rdna2_hq *h = q;

	return (h->ring != NULL ? h->ring : h);
}

/* Did the CP stop moving on this queue? (rptr report, dwords) */
uint32_t
rdna2_fe_q_rptr(struct rdna2_softc *sc, void *q)
{
	(void)sc;
	return (rdna2_hq_rptr(fe_q_hw(q)));
}

static void
fe_q_report(struct rdna2_softc *sc, void *q, const char *why)
{
	rdna2_hq_report(sc, fe_q_hw(q), why);
}

/*
 * --- copy queues (SDMA0; rdna2_sdma.c runs the engine) ---
 *
 * A copy queue owns a window of RDNA2_FE_CQ_PAGES kernel pages, mapped
 * read-only at RDNA2_FE_CQ_VA + slot * RDNA2_FE_CQ_BYTES in its VM (below
 * the client arena, so no client address the front-end accepts reaches
 * it). Submission k writes its SDMA packets into IB slot k % RDNA2_FE_CQ_IBS
 * of the window; the front-end keeps fewer submissions than that pending,
 * so a slot is rewritten only after the engine finished the one before.
 * The ops were checked by the front-end (fe/queue.rs): every address is in
 * the client arena, sizes are bounded, fills are dword-aligned.
 */
#define CQ_CHUNK		(2u << 20)	/* bytes per COPY/FILL packet */
CTASSERT(RDNA2_FE_CQ_IB_BYTES % PAGE_SIZE == 0);
CTASSERT(RDNA2_FE_CQ_PAGES * PAGE_SIZE ==
    RDNA2_FE_CQ_IBS * RDNA2_FE_CQ_IB_BYTES);
CTASSERT(RDNA2_FE_VA_BASE >= RDNA2_FE_CQ_VA +
    RDNA2_FE_CQ_MAX * RDNA2_FE_CQ_IBS * RDNA2_FE_CQ_IB_BYTES);
/*
 * The largest submission: ATRIUM_GPU_COPY_MAX_BYTES in CQ_CHUNK pieces,
 * plus one short piece per op, 7 dwords each, then padding to 8.
 */
CTASSERT(((ATRIUM_GPU_COPY_MAX_BYTES / CQ_CHUNK + ATRIUM_GPU_COPY_MAX_OPS) *
    7 + 7) * 4 <= RDNA2_FE_CQ_IB_BYTES);
#define CQ_SDMA_COPY		0x00000001u	/* COPY, COPY_LINEAR */
#define CQ_SDMA_FILL		0x8000000bu	/* CONST_FILL, dwords */
#define CQ_SDMA_NOP		0x00000000u

struct rdna2_cq {
	u_int		slot;		/* window index; ~0u: none */
	struct rdna2_vm	*vm;
	uint64_t	va;		/* the window, in vm */
	u_int		next;		/* submissions so far */
	struct rdna2_cq_track t;	/* on the ring; sdma_mtx */
	void		*page[RDNA2_FE_CQ_PAGES];
	struct rdna2_cq	*park_next;	/* sc->cq_parked */
	u_int		park_resets;	/* gpu_resets_ok when parked */
	int32_t		blame;		/* as rdna2_hq's: its app; 0 none */
	uint32_t	blame_uid;
};

bool
rdna2_fe_copy_on(struct rdna2_softc *sc)
{
	return (sc->copy_on);
}

bool
rdna2_fe_copy_unchecked(struct rdna2_softc *sc)
{
	return ((sc->inject & RDNA2_INJECT_COPY_UNCHECKED) != 0);
}

/*
 * FEAT_CACHE_ISOLATED holds: the upkeep is on (no RDNA2_INJECT_NO_CACHE)
 * and no copy queue is offered (their GCR_REQ layout is unchecked).
 */
bool
rdna2_fe_cache_isolated(struct rdna2_softc *sc)
{
	return ((sc->inject & RDNA2_INJECT_NO_CACHE) == 0 && !sc->copy_on);
}

static void *
fe_cq_new(struct rdna2_softc *sc, void *vm, int32_t blame, uint32_t uid,
    int *err)
{
	struct rdna2_cq *q;
	u_int i, slot;

	if (!sc->copy_on) {
		*err = EINVAL;
		return (NULL);
	}
	if ((*err = rdna2_sdma_up(sc)) != 0)
		return (NULL);
	q = malloc(sizeof(*q), M_RDNA2FE, M_WAITOK | M_ZERO);
	q->slot = ~0u;
	q->vm = vm;
	q->blame = blame;	/* no work runs before it is returned */
	q->blame_uid = uid;
	q->t.blame = blame;
	q->t.blame_uid = uid;
	mtx_lock(&sc->sdma_mtx);
	for (slot = 0; slot < RDNA2_FE_CQ_MAX; slot++)
		if ((sc->cq_slots & (1u << slot)) == 0)
			break;
	if (slot < RDNA2_FE_CQ_MAX) {
		sc->cq_slots |= 1u << slot;
		sc->cq_live[slot] = &q->t;
	}
	mtx_unlock(&sc->sdma_mtx);
	if (slot == RDNA2_FE_CQ_MAX) {
		free(q, M_RDNA2FE);
		*err = EBUSY;
		return (NULL);
	}
	q->slot = slot;
	q->va = RDNA2_FE_CQ_VA + (uint64_t)slot * RDNA2_FE_CQ_BYTES;
	for (i = 0; i < RDNA2_FE_CQ_PAGES; i++) {
		q->page[i] = contigmalloc(PAGE_SIZE, M_RDNA2FE,
		    M_NOWAIT | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		if (q->page[i] == NULL) {
			*err = ENOMEM;
			fe_cq_free(sc, q);
			return (NULL);
		}
	}
	sx_xlock(&sc->vm_sx);
	for (i = 0; i < RDNA2_FE_CQ_PAGES && *err == 0; i++)
		*err = rdna2_vm_map(sc, q->vm, q->va + (uint64_t)i * PAGE_SIZE,
		    vtophys(q->page[i]), RDNA2_VM_R | RDNA2_VM_UC);
	if (*err == 0 && rdna2_vm_flush(sc, q->vm) != 0)
		*err = EIO;
	sx_xunlock(&sc->vm_sx);
	if (*err != 0) {
		fe_cq_free(sc, q);
		return (NULL);
	}
	return (q);
}

/* Where submission packets go: one IB slot, a run of whole pages. */
struct cq_ib {
	uint32_t	*pg[RDNA2_FE_CQ_IB_BYTES / PAGE_SIZE];
	u_int		 n;		/* dwords written */
};

static bool
cq_put(struct cq_ib *ib, uint32_t v)
{
	if (ib->n >= RDNA2_FE_CQ_IB_BYTES / 4)
		return (false);
	ib->pg[ib->n / (PAGE_SIZE / 4)][ib->n % (PAGE_SIZE / 4)] = v;
	ib->n++;
	return (true);
}

static int
fe_cq_submit(struct rdna2_softc *sc, void *p,
    const struct atrium_gpu_copy_op *ops, u_int nops, u_int vmid,
    uint32_t *seq)
{
	struct rdna2_cq *q = p;
	struct cq_ib ib;
	uint64_t done, c, src, dst;
	u_int s, i;
	bool ok = true;
	int err;

	if (nops == 0 || nops > ATRIUM_GPU_COPY_MAX_OPS)
		return (EINVAL);
	s = q->next % RDNA2_FE_CQ_IBS;
	ib.n = 0;
	for (i = 0; i < nitems(ib.pg); i++)
		ib.pg[i] = q->page[s * (RDNA2_FE_CQ_IB_BYTES / PAGE_SIZE) + i];
	for (i = 0; i < nops && ok; i++) {
		const struct atrium_gpu_copy_op *o = &ops[i];

		if (o->size == 0 || (o->op != ATRIUM_GPU_COPY_OP_COPY &&
		    o->op != ATRIUM_GPU_COPY_OP_FILL))
			return (EINVAL);
		for (done = 0; done < o->size && ok; done += c) {
			c = MIN(o->size - done, CQ_CHUNK);
			src = o->src_va + done;
			dst = o->dst_va + done;
			if (o->op == ATRIUM_GPU_COPY_OP_COPY) {
				ok = cq_put(&ib, CQ_SDMA_COPY) &&
				    cq_put(&ib, (uint32_t)c - 1) &&
				    cq_put(&ib, 0) &&
				    cq_put(&ib, (uint32_t)src) &&
				    cq_put(&ib, (uint32_t)(src >> 32)) &&
				    cq_put(&ib, (uint32_t)dst) &&
				    cq_put(&ib, (uint32_t)(dst >> 32));
			} else {
				ok = cq_put(&ib, CQ_SDMA_FILL) &&
				    cq_put(&ib, (uint32_t)dst) &&
				    cq_put(&ib, (uint32_t)(dst >> 32)) &&
				    cq_put(&ib, o->value) &&
				    cq_put(&ib, (uint32_t)c - 1);
			}
		}
	}
	while (ok && ib.n % 8 != 0)	/* sdma_v5_2_ring_pad_ib */
		ok = cq_put(&ib, CQ_SDMA_NOP);
	if (!ok)
		return (E2BIG);
	wmb();
	err = rdna2_sdma_submit_ib(sc, q->va + (uint64_t)s *
	    RDNA2_FE_CQ_IB_BYTES, ib.n, vmid,
	    (sc->inject & RDNA2_INJECT_SDMA_HANG) != 0 &&
	    ops[0].op == ATRIUM_GPU_COPY_OP_FILL &&
	    ops[0].value == RDNA2_INJECT_SDMA_MARK, &q->t, seq);
	if (err != 0)
		return (err);
	q->next++;
	return (0);
}

/* Faults the IH has seen under `vmid` so far (only grows). */
uint32_t
rdna2_fe_vmid_faults(struct rdna2_softc *sc, u_int vmid)
{
	return (vmid < nitems(sc->vmid_faults) ?
	    atomic_load_acq_32(&sc->vmid_faults[vmid]) : 0);
}

/* `seq` lies in the track's dead range (sdma_mtx held). */
static bool
cq_dead(const struct rdna2_cq_track *t, uint32_t seq)
{
	return (t->dead && (int32_t)(seq - t->dead_lo) >= 0 &&
	    (int32_t)(t->dead_hi - seq) >= 0);
}

/*
 * Submission `seq` of this queue: RDNA2_FE_CQ_DONE once its trap went
 * through the IH, RDNA2_FE_CQ_DEAD if an engine reset dropped it (checked
 * first: later work lands with higher sequences), else pending.
 */
int
rdna2_fe_cq_state(struct rdna2_softc *sc, void *p, uint32_t seq)
{
	struct rdna2_cq *q = p;
	bool dead, spared;

	mtx_lock(&sc->sdma_mtx);
	dead = cq_dead(&q->t, seq);
	spared = q->t.spare && (int32_t)(seq - q->t.spare_lo) >= 0 &&
	    (int32_t)(q->t.spare_hi - seq) >= 0;
	mtx_unlock(&sc->sdma_mtx);
	if (dead)
		return (spared ? RDNA2_FE_CQ_SPARED : RDNA2_FE_CQ_DEAD);
	return (rdna2_sdma_seen(sc, seq) ? RDNA2_FE_CQ_DONE :
	    RDNA2_FE_CQ_PENDING);
}

/* Nothing of the queue's is left on the engine. */
static bool
cq_idle(struct rdna2_softc *sc, struct rdna2_cq *q)
{
	bool idle;

	mtx_lock(&sc->sdma_mtx);
	idle = !q->t.any || rdna2_sdma_done(q->t.last) ||
	    cq_dead(&q->t, q->t.last);
	mtx_unlock(&sc->sdma_mtx);
	return (idle);
}

/*
 * The engine is stuck on q's work: reset it (halt it if that fails), and
 * charge q's app for it (rdna2_charge_copy).
 */
static void
cq_reset_charged(struct rdna2_softc *sc, struct rdna2_cq *q)
{
	struct rdna2_cq_track *t;
	bool wedged;
	u_int i;

	/* Lost by its account's own doing, on each of its copy queues. */
	mtx_lock(&sc->sdma_mtx);
	q->t.owes = true;
	for (i = 0; i < nitems(sc->cq_live); i++)
		if ((t = sc->cq_live[i]) != NULL && rdna2_same_account(t->blame,
		    t->blame_uid, q->blame, q->blame_uid))
			t->owes = true;
	mtx_unlock(&sc->sdma_mtx);
	wedged = rdna2_sdma_reset(sc) != 0;
	if (wedged)
		rdna2_sdma_wedge(sc);
	rdna2_charge_copy(sc, q->blame, q->blame_uid, wedged);
	sc->copy_charge_uid = q->blame_uid;
	atomic_add_int(&sc->copy_charges, 1);
}

/*
 * The queue's oldest work, `head`, did not land within the hang check.
 * 0: the engine did run it (only its trap went unseen). EBUSY: other
 * work is ahead of it on the shared ring, so the engine is stuck on that,
 * not on this queue; that queue's own check fires and resets. Otherwise
 * the engine is stuck on this queue's work and is reset
 * (rdna2_sdma_reset; halted if that fails): the error is EIO.
 */
static int
fe_cq_hang(struct rdna2_softc *sc, void *p, uint32_t head)
{
	struct rdna2_cq *q = p;

	(void)rdna2_ih_drain(sc, NULL);
	if (cq_idle(sc, q))
		return (0);
	if ((int32_t)(head - atomic_load_acq_32(&sc->sdma_seen)) > 1 &&
	    !rdna2_sdma_done(head - 1))
		return (EBUSY);
	cq_reset_charged(sc, q);
	return (EIO);
}

/*
 * Stopped: the engine no longer reads the window. No wait here: the
 * caller has already waited (fe/queue.rs settle, holding no lock). Work
 * still on the engine is dropped by a reset (halted if that fails),
 * charged to q's app only if `charge` (the engine was stuck on q's own
 * VM's work), else uncharged.
 */
static void
fe_cq_stop(struct rdna2_softc *sc, void *p, bool charge)
{
	struct rdna2_cq *q = p;
	bool wedged;

	if (cq_idle(sc, q))
		return;
	device_printf(sc->dev, "fe: copy queue %u: work %#x did not finish "
	    "at close (%s)\n", q->slot, q->t.last, charge ? "stuck on its "
	    "own work: charged" : "uncharged");
	if (charge) {
		cq_reset_charged(sc, q);
		return;
	}
	wedged = rdna2_sdma_reset(sc) != 0;
	if (wedged)
		rdna2_sdma_wedge(sc);
	rdna2_charge_copy(sc, 0, 0, wedged);
	atomic_add_int(&sc->copy_uncharged, 1);
}

/*
 * How long one submission must stay the oldest not landed (the ring head)
 * for a settle that reaches its cap to charge its owner (RDNA2_FE_HEAD_MS;
 * the injects for si_client_test 9e to 9g change it).
 */
uint32_t
rdna2_fe_head_ms(struct rdna2_softc *sc)
{
	if ((sc->inject & RDNA2_INJECT_SETTLE_NOHEAD) != 0)
		return (UINT32_MAX);
	if ((sc->inject & RDNA2_INJECT_SETTLE_SHORT) != 0)
		return (0);
	return (RDNA2_FE_HEAD_MS);
}

/* The sequence number of the oldest copy-engine work not landed. */
uint32_t
rdna2_fe_sdma_stuck(struct rdna2_softc *sc)
{
	(void)sc;
	return (rdna2_sdma_next());
}

static void	fe_cq_release(struct rdna2_softc *sc, struct rdna2_cq *q);

/*
 * Copy queues whose window's flush failed go once a GPU reset has completed
 * since, or the device is dead (`all`: bus mastering is off). At most one a slot.
 */
static void
fe_cq_unpark(struct rdna2_softc *sc, bool all)
{
	struct rdna2_cq **pp, *q, *done = NULL;
	const u_int now = atomic_load_acq_int(&sc->gpu_resets_ok);

	mtx_lock(&sc->sdma_mtx);
	for (pp = &sc->cq_parked; (q = *pp) != NULL;) {
		if (!all && !sc->gpu_dead && q->park_resets == now) {
			pp = &q->park_next;
			continue;
		}
		*pp = q->park_next;
		q->park_next = done;
		done = q;
		sc->cq_nparked--;
	}
	mtx_unlock(&sc->sdma_mtx);
	while ((q = done) != NULL) {
		done = q->park_next;
		fe_cq_release(sc, q);
	}
}

static void
fe_cq_free(struct rdna2_softc *sc, void *p)
{
	struct rdna2_cq *q = p;
	u_int i;

	int err = 0;

	fe_cq_stop(sc, q, false);
	if (q->slot != ~0u && q->page[RDNA2_FE_CQ_PAGES - 1] != NULL) {
		sx_xlock(&sc->vm_sx);
		for (i = 0; i < RDNA2_FE_CQ_PAGES; i++)
			(void)rdna2_vm_unmap(sc, q->vm, q->va +
			    (uint64_t)i * PAGE_SIZE);
		/* The PTEs are gone: any reset completed from here on will do. */
		q->park_resets = atomic_load_acq_int(&sc->gpu_resets_ok);
		err = rdna2_vm_flush(sc, q->vm);
		sx_xunlock(&sc->vm_sx);
	}
	q->vm = NULL;
	if (err != 0) {
		/* The hub may still hold its pages: they and the slot wait. */
		mtx_lock(&sc->sdma_mtx);
		sc->cq_live[q->slot] = NULL;
		q->park_next = sc->cq_parked;
		sc->cq_parked = q;
		sc->cq_nparked++;
		mtx_unlock(&sc->sdma_mtx);
		return;
	}
	fe_cq_release(sc, q);
}

static void
fe_cq_release(struct rdna2_softc *sc, struct rdna2_cq *q)
{
	u_int i;

	for (i = 0; i < RDNA2_FE_CQ_PAGES; i++)
		if (q->page[i] != NULL)
			contigfree(q->page[i], PAGE_SIZE, M_RDNA2FE);
	if (q->slot != ~0u) {
		mtx_lock(&sc->sdma_mtx);
		sc->cq_slots &= ~(1u << q->slot);
		sc->cq_live[q->slot] = NULL;
		mtx_unlock(&sc->sdma_mtx);
	}
	free(q, M_RDNA2FE);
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

/*
 * --- the entry points Rust calls ---
 *
 * Each holds reset_sx shared, so a GPU reset (rdna2_recover.c) never runs
 * under a register sequence of theirs. Once the device is dead, new work
 * and new objects are refused; closing still works (the halves that
 * touch GC are skipped: dead queues are not live, the engines wedged).
 */
/* ... and holds GFX on (no GFXOFF under a GC register access). */
#define FE_GATE(sc)	do {						\
	sx_slock(&(sc)->reset_sx);					\
	rdna2_gfx_get(sc);						\
} while (0)
#define FE_UNGATE(sc)	do {						\
	rdna2_gfx_put(sc);						\
	sx_sunlock(&(sc)->reset_sx);					\
} while (0)

void *
rdna2_fe_vm_new(struct rdna2_softc *sc, int *err)
{
	void *r = NULL;

	FE_GATE(sc);
	if (sc->gpu_dead)
		*err = EIO;
	else
		r = fe_vm_new(sc, err);
	FE_UNGATE(sc);
	return (r);
}

void
rdna2_fe_vm_free(struct rdna2_softc *sc, void *vm)
{
	FE_GATE(sc);
	fe_vm_free(sc, vm);
	FE_UNGATE(sc);
}

int
rdna2_fe_vm_map_bo(struct rdna2_softc *sc, void *vm, uint64_t va, void *bo,
    size_t n, uint64_t prot)
{
	int err;

	FE_GATE(sc);
	err = bo != NULL && sc->gpu_dead ? EIO :
	    fe_vm_map_bo(sc, vm, va, bo, n, prot);
	FE_UNGATE(sc);
	return (err);
}

void *
rdna2_fe_q_new(struct rdna2_softc *sc, bool gfx, uint32_t vmid, int32_t blame,
    uint32_t uid, uint32_t kind, uint64_t owner, int *err)
{
	void *r = NULL;

	FE_GATE(sc);
	if (sc->gpu_dead)
		*err = EIO;
	else if (rdna2_fe_banned(sc, blame, uid, blame != 0))	/* minted: pause too */
		*err = EBUSY;
	else if ((*err = rdna2_hq_kiq_ensure(sc)) != 0)
		*err = EIO;	/* no GL2 flushes: no client queues */
	else
		r = fe_q_new(sc, gfx, vmid, blame, uid, kind, owner, err);
	FE_UNGATE(sc);
	return (r);
}

void
rdna2_fe_q_stop(struct rdna2_softc *sc, void *q)
{
	FE_GATE(sc);
	fe_q_stop(sc, q);
	FE_UNGATE(sc);
}

void
rdna2_fe_q_free(struct rdna2_softc *sc, void *q)
{
	FE_GATE(sc);
	fe_q_free(sc, q);
	FE_UNGATE(sc);
}

int
rdna2_fe_q_submit(struct rdna2_softc *sc, void *q, uint64_t va, u_int dw,
    u_int vmid, uint32_t *seq)
{
	int err;

	struct rdna2_hq *h = q;
	bool banned = false;

	FE_GATE(sc);
	/* A minted client's queue: its jail or uid banned, or all paused. */
	if (h->blame != 0) {
		mtx_lock(&sc->hq_mtx);
		banned = rdna2_banned(sc, h->blame, h->blame_uid) ||
		    rdna2_mint_paused(sc);
		mtx_unlock(&sc->hq_mtx);
	}
	err = sc->gpu_dead ? EIO : banned ? EBUSY :
	    fe_q_submit(sc, q, va, dw, vmid, seq);
	FE_UNGATE(sc);
	return (err);
}

int
rdna2_fe_q_reset(struct rdna2_softc *sc, void *q)
{
	bool beside;
	int err;

	/* First of all: nothing done here may let the next account's job in. */
	mtx_lock(&sc->hq_mtx);
	beside = rdna2_turn_beside(sc, q);
	mtx_unlock(&sc->hq_mtx);
	rdna2_turn_drop(sc, q, false);	/* the queue is lost: the rest never runs */
	FE_GATE(sc);
	err = sc->gpu_dead ? EIO : fe_q_reset(sc, q);
	/* One that failed owes a GPU reset, which is charged (hq_mark_bad). */
	if (err == 0) {
		mtx_lock(&sc->hq_mtx);
		rdna2_kill_note(sc, q, beside);
		mtx_unlock(&sc->hq_mtx);
	}
	FE_UNGATE(sc);
	return (err);
}

void
rdna2_fe_q_report(struct rdna2_softc *sc, void *q, const char *why)
{
	FE_GATE(sc);
	if (!sc->gpu_dead)
		fe_q_report(sc, q, why);
	FE_UNGATE(sc);
}

/*
 * Submission `seq` of a compute queue: RDNA2_FE_CQ_DEAD if a GPU reset
 * dropped it (checked first: later work lands with higher sequences), or
 * its fence landed but a wave kill for another queue of its VM took work of
 * it; RDNA2_FE_CQ_DONE once its fence landed, else pending.
 */
bool
rdna2_fe_gfx_on(struct rdna2_softc *sc)
{
	return (sc->gfx_offer);
}

void
rdna2_fe_spared(struct rdna2_softc *sc)
{
	atomic_add_int(&sc->spared_jobs, 1);
}

int
rdna2_fe_q_state(struct rdna2_softc *sc, void *q, uint32_t seq)
{
	struct rdna2_hq *hw;
	int state;
	bool done;

	if (sc->turns && rdna2_turn_state(sc, q, seq, &state))
		return (state);
	hw = q;
	/*
	 * The fence is read first and dead wins: jobs that are dropped get
	 * their dead range before the fence passes them (rdna2_hq_skip), so
	 * the other order could miss the range and then see the fence. No lock
	 * is held here: the order rests on rdna2_hq_landed's
	 * atomic_load_acq_32 of the fence word, which pairs with the store
	 * release in rdna2_hq_skip.
	 */
	done = rdna2_hq_done(hw, seq);
	if (rdna2_hq_dead(sc, hw, seq))
		return (rdna2_hq_spared(sc, hw, seq) ? RDNA2_FE_CQ_SPARED :
		    RDNA2_FE_CQ_DEAD);
	if (!done)
		return (RDNA2_FE_CQ_PENDING);
	return (rdna2_hq_killed(sc, q, seq) ? RDNA2_FE_CQ_DEAD :
	    RDNA2_FE_CQ_DONE);
}

void *
rdna2_fe_cq_new(struct rdna2_softc *sc, void *vm, int32_t blame,
    uint32_t uid, int *err)
{
	void *r = NULL;

	FE_GATE(sc);
	if (sc->gpu_dead)
		*err = EIO;
	else if (rdna2_fe_banned(sc, blame, uid, blame != 0))
		*err = EBUSY;
	else if ((*err = rdna2_hq_kiq_ensure(sc)) != 0)
		*err = EIO;	/* no GL2 flushes: no client queues */
	else
		r = fe_cq_new(sc, vm, blame, uid, err);
	FE_UNGATE(sc);
	return (r);
}

int
rdna2_fe_cq_submit(struct rdna2_softc *sc, void *q,
    const struct atrium_gpu_copy_op *ops, u_int nops, u_int vmid,
    uint32_t *seq)
{
	struct rdna2_cq *c = q;
	int err;

	FE_GATE(sc);
	/* As rdna2_fe_q_submit: a banned app's, or during a pause any minted. */
	err = sc->gpu_dead ? EIO :
	    c->blame != 0 && rdna2_fe_banned(sc, c->blame, c->blame_uid, true) ?
	    EBUSY : fe_cq_submit(sc, q, ops, nops, vmid, seq);
	FE_UNGATE(sc);
	return (err);
}

int
rdna2_fe_cq_hang(struct rdna2_softc *sc, void *q, uint32_t head)
{
	int err;

	FE_GATE(sc);
	err = sc->gpu_dead ? EIO : fe_cq_hang(sc, q, head);
	FE_UNGATE(sc);
	return (err);
}

void
rdna2_fe_cq_stop(struct rdna2_softc *sc, void *q, bool charge)
{
	FE_GATE(sc);
	fe_cq_stop(sc, q, charge);
	FE_UNGATE(sc);
}

void
rdna2_fe_cq_free(struct rdna2_softc *sc, void *q)
{
	FE_GATE(sc);
	fe_cq_free(sc, q);
	FE_UNGATE(sc);
}

/* Start a settle wait: the engine's read pointer now. */
void
rdna2_fe_wait_begin(struct rdna2_softc *sc, struct rdna2_fe_wait *w)
{
	FE_GATE(sc);
	w->last = sc->gpu_dead ? 0 : rdna2_sdma_rptr(sc);
	FE_UNGATE(sc);
	w->stall_ms = w->total_ms = 0;
}

/*
 * One step of a settle wait, holding no lock across the sleep (a GPU
 * recovery and the front end's service pass go on meanwhile): sleep 1 ms,
 * then note whether the engine's read pointer moved. false: the wait is
 * over its cap (RDNA2_FE_SETTLE_MS).
 */
bool
rdna2_fe_wait_tick(struct rdna2_softc *sc, struct rdna2_fe_wait *w)
{
	uint32_t r;

	if (w->total_ms >= ((sc->inject & (RDNA2_INJECT_SETTLE_SHORT |
	    RDNA2_INJECT_SETTLE_NOHEAD)) != 0 ? 10 : RDNA2_FE_SETTLE_MS))
		return (false);
	pause_sbt("rdna2cw", SBT_1MS, 0, 0);
	w->total_ms++;
	FE_GATE(sc);
	r = sc->gpu_dead ? w->last : rdna2_sdma_rptr(sc);
	FE_UNGATE(sc);
	w->stall_ms = r != w->last ? 0 : w->stall_ms + 1;
	w->last = r;
	return (true);
}

/* --- the service task --- */

static void
fe_task(void *arg, int pending __unused)
{
	struct rdna2_softc *sc = arg;
	uint32_t faults;

	const char *why;

	faults = atomic_readandclear_32(&sc->fe_fault_vmids);
	if (faults != 0 && !sc->gpu_dead) {
		rdna2_gfx_get(sc);
		rdna2_gmc_fault_clear(sc);
		rdna2_gfx_put(sc);
	}
	rdna2_turn_check(sc);
	rdna2_rs_fe_service(sc, faults);
	/* A reset is owed: do it, then fail what it dropped at once. */
	if (rdna2_recover_needed(sc, &why)) {
		(void)rdna2_recover(sc, why);
		rdna2_rs_fe_service(sc, 0);
	}
	rdna2_turn_run(sc);
	if (!sc->recovering) {
		fe_gl2_drain(sc);
		fe_cq_unpark(sc, false);
	}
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
	if (!sc->recovering && !sc->gpu_dead)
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
	if ((err = rdna2_hq_slots_check(sc)) != 0 ||
	    (err = rdna2_vm_init(sc)) != 0)
		return (err);
	/*
	 * The cleaner's pages, before any client can open the node. If they
	 * are not mapped, every handover's clean fails (closed: no queue).
	 */
	(void)rdna2_clean_prepare(sc);
	rdna2_gds_zero(sc, "attach");
	/*
	 * Turns share the cores in time only: owners at once (excl 0, or
	 * gfx_share's work of several on the ring) and the copy engine, which
	 * runs beside a turn and shares its fault-default page, are not
	 * covered.
	 */
	if (sc->turns && rdna2_hq_queues(sc) != RDNA2_HQ_QUEUES) {
		device_printf(sc->dev, "turns: refused: the slots set aside are "
		    "for %d queues a pipe: off\n", RDNA2_HQ_QUEUES);
		sc->turns = false;
	}
	if (sc->turns && (!sc->excl || sc->gq_share || sc->copy_on)) {
		device_printf(sc->dev, "turns: refused with excl %d, gfx_share "
		    "%d, copy queues %d: off\n", sc->excl, sc->gq_share,
		    sc->copy_on);
		sc->turns = false;
	}
	if (sc->turns) {
		sc->hq_slots |= 1u << RDNA2_CLEAN_SLOT;
		device_printf(sc->dev, "turns: on, %u ms a job while others "
		    "wait, %u ms while the compositor does\n", sc->turn_ms,
		    sc->turn_comp_ms);
	}
	if (sc->turns || sc->gq_share)
		(void)rdna2_switch_prepare(sc);
	sx_init(&sc->vm_sx, "rdna2 vm");
	sx_init(&sc->reset_sx, "rdna2 reset");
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
	unit--;
	/*
	 * Unminted clients are trusted as the node's owner (one owner per
	 * jail and uid, fe_q_hold): the node must be root's alone.
	 */
	if (sc->fe_cdev->si_mode != 0600 || sc->fe_cdev->si_uid != UID_ROOT ||
	    sc->fe_cdev->si_gid != GID_WHEEL) {
		device_printf(sc->dev, "fe: /dev/atrium-gpu%d is %o %u:%u, not "
		    "0600 root:wheel; refused\n", unit, sc->fe_cdev->si_mode,
		    sc->fe_cdev->si_uid, sc->fe_cdev->si_gid);
		rdna2_fe_stop(sc);
		return (EPERM);
	}
	a.mda_devsw = &rdna2_ctl_cdevsw;
	if ((err = make_dev_s(&a, &sc->fe_ctl_cdev, "atrium-gpu%dctl",
	    unit)) != 0) {
		device_printf(sc->dev, "fe: no /dev/atrium-gpu%dctl (%d)\n",
		    unit, err);
		rdna2_fe_stop(sc);
		return (err);
	}
	device_printf(sc->dev, "fe: client node /dev/%s, control node /dev/%s\n",
	    devtoname(sc->fe_cdev), devtoname(sc->fe_ctl_cdev));
	return (0);
}

/* EBUSY while a client object is open; the caller then keeps the device. */
int
rdna2_fe_stop(struct rdna2_softc *sc)
{
	if (!sc->fe_on)
		return (0);
	if (sc->fe_ctl_cdev != NULL)
		destroy_dev(sc->fe_ctl_cdev);	/* waits for threads inside */
	sc->fe_ctl_cdev = NULL;
	if (sc->fe_cdev != NULL)
		destroy_dev(sc->fe_cdev);
	sc->fe_cdev = NULL;
	if (sc->fe_objs[RDNA2_FE_VM] + sc->fe_objs[RDNA2_FE_BO] +
	    sc->fe_objs[RDNA2_FE_QUEUE] + sc->fe_objs[RDNA2_FE_SYNCOBJ] +
	    sc->fe_objs[RDNA2_FE_CLIENT] != 0) {
		device_printf(sc->dev, "fe: still open: %u VMs, %u BOs, %u "
		    "queues, %u syncobjs, %u minted clients\n",
		    sc->fe_objs[RDNA2_FE_VM], sc->fe_objs[RDNA2_FE_BO],
		    sc->fe_objs[RDNA2_FE_QUEUE], sc->fe_objs[RDNA2_FE_SYNCOBJ],
		    sc->fe_objs[RDNA2_FE_CLIENT]);
		return (EBUSY);
	}
	rdna2_gfxoff_stop(sc);		/* GFX up for the teardown */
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
	rdna2_clean_turn_free(sc);	/* the task that used it is gone */
	/* Last parked pages: one more flush, or no more bus mastering. */
	if (sc->gl2_parked != NULL) {
		if (sc->gpu_dead || fe_gl2_sync(sc) != 0)
			pci_disable_busmaster(sc->dev);
		rdna2_fe_gl2_unpark(sc, true);
	}
	if (sc->cq_parked != NULL) {
		pci_disable_busmaster(sc->dev);
		fe_cq_unpark(sc, true);
	}
	fe_vq_ring_free(sc);		/* the KIQ, which unmaps it, still runs */
	rdna2_rs_fe_free(sc->fe_state);
	sc->fe_state = NULL;
	sx_destroy(&sc->vm_sx);
	sx_destroy(&sc->reset_sx);
	return (0);
}
