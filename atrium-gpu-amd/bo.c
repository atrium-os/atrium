/*
 * bo.c — DMA pages and the backend half of buffer objects.
 *
 * `amd_dma_page_alloc`/`_free` are the per-page bus_dma(9) primitive the GPUVM
 * page tables are built from (vm.c). (The device-global IH ring has its own
 * page, allocated by the base module in ih.c.) A buffer object's backing store
 * (bus_dma System pages or VRAM) is allocated and freed here; the BO itself,
 * its fd, its bindings into VMs and its lifetime are the Rust front-end's
 * (rs/bo.rs).
 */
#include "atrium_gpu_amd.h"
#include "atrium_gpu_amd_abi.h"	/* ATRIUM_GPU_BO_VRAM, CPU_ACCESS flags */

#include <sys/memdesc.h>
#include <sys/mman.h>
#include <sys/proc.h>
#include <sys/rwlock.h>

#include <vm/vm.h>
#include <vm/vm_extern.h>
#include <vm/vm_map.h>
#include <vm/vm_object.h>
#include <vm/vm_page.h>
#include <vm/vm_pageout.h>
#include <vm/vm_pager.h>
#include <vm/vm_phys.h>
#include <vm/pmap.h>

#include "rs/glue.h"

/*
 * bus_dmamap_load callback: record each page's bus address. With a tag whose
 * maxsegsz == PAGE_SIZE the loader hands us one segment per page, so the GPUVM
 * can map a PTE per page (scatter-gather: backing pages need not be contiguous).
 */
struct amd_bo_load {
	bus_addr_t	*pages;
	int		 npages;	/* segments stored (out) */
	int		 max;		/* capacity of pages[] (in) */
	int		 error;
};

static void
amd_bo_load_cb(void *arg, bus_dma_segment_t *segs, int nseg, int error)
{
	struct amd_bo_load *l = arg;
	int i;

	l->error = error;
	if (error != 0)
		return;
	/* Bound by the CALLER's array, not a global maximum: pages[] is sized
	 * to its BO now, and this callback also serves the single-page helper. */
	for (i = 0; i < nseg && i < l->max; i++)
		l->pages[i] = segs[i].ds_addr;
	l->npages = nseg;
}

/*
 * Allocate one page of DMA-able memory through bus_dma(9) — the real-silicon
 * path (IOMMU-ready bus address, not vtophys), used for every device-walked
 * internal page (the IH ring and each VM's page-directory/page-table pages).
 * Coherent + page-granular, so p->gpa is the page's bus address.
 */
int
amd_dma_page_alloc(struct atrium_amd_softc *sc, struct atrium_amd_dma_page *p)
{
	struct amd_bo_load load;
	bus_addr_t seg;
	int err;

	err = bus_dma_tag_create(bus_get_dma_tag(sc->dev), PAGE_SIZE, 0,
	    BUS_SPACE_MAXADDR, BUS_SPACE_MAXADDR, NULL, NULL,
	    PAGE_SIZE, 1, PAGE_SIZE, 0, NULL, NULL, &p->tag);
	if (err != 0)
		return (err);
	err = bus_dmamem_alloc(p->tag, &p->kva,
	    BUS_DMA_WAITOK | BUS_DMA_ZERO | BUS_DMA_COHERENT, &p->map);
	if (err != 0) {
		bus_dma_tag_destroy(p->tag);
		p->tag = NULL;
		return (err);
	}
	load.pages = &seg;
	load.npages = 0;
	load.max = 1;		/* &seg is ONE entry — the callback must not run past it */
	load.error = 0;
	err = bus_dmamap_load(p->tag, p->map, p->kva, PAGE_SIZE, amd_bo_load_cb,
	    &load, BUS_DMA_NOWAIT);
	if (err != 0 || load.error != 0 || load.npages != 1) {
		bus_dmamem_free(p->tag, p->kva, p->map);
		bus_dma_tag_destroy(p->tag);
		p->kva = NULL;
		p->tag = NULL;
		return (err != 0 ? err : EIO);
	}
	p->gpa = seg;
	return (0);
}

void
amd_dma_page_free(struct atrium_amd_dma_page *p)
{
	if (p->kva != NULL) {
		bus_dmamap_unload(p->tag, p->map);
		bus_dmamem_free(p->tag, p->kva, p->map);
		p->kva = NULL;
	}
	if (p->tag != NULL) {
		bus_dma_tag_destroy(p->tag);
		p->tag = NULL;
	}
}

/*
 * amd backend: allocate a BO's backing store into a (front-end-owned) bo.
 * VRAM-resident BOs carve device-local pages from vram.c (no bus_dma / no CPU map —
 * VRAM is GPU-only; userspace populates it with a GPU copy from a System staging
 * BO; pages[] hold VRAM offsets). System BOs go through bus_dma(9) — the real-
 * silicon path (proper bus addresses, IOMMU-ready), one page-granular segment
 * per page for the GPUVM to map. Self-cleaning on failure; fills pages/size and
 * bumps bo_count on success.
 */
static int
amd_bo_alloc_sys_backing(struct atrium_amd_softc *sc, int npages,
    uint64_t rounded, vm_page_t **sys_out, bus_addr_t **pages_out,
    bus_dma_tag_t *dmat_out, bus_dmamap_t *dmamap_out)
{
	struct amd_bo_load load;
	vm_page_t *sys_pages;
	bus_addr_t *pages;
	bus_dma_tag_t dmat = NULL;
	bus_dmamap_t dmamap = NULL;
	int err;

	pages = malloc((size_t)npages * sizeof(bus_addr_t), M_DEVBUF,
	    M_WAITOK | M_ZERO);
	sys_pages = malloc((size_t)npages * sizeof(vm_page_t), M_DEVBUF,
	    M_WAITOK | M_ZERO);
	for (int i = 0; i < npages; i++) {
		vm_page_t m = vm_page_alloc_noobj(VM_ALLOC_WAITOK |
		    VM_ALLOC_ZERO | VM_ALLOC_WIRED);
		if (m == NULL) {
			for (int j = 0; j < i; j++) {
				sys_pages[j]->oflags = VPO_UNMANAGED;
				if (vm_page_unwire_noq(sys_pages[j]))
					vm_page_free(sys_pages[j]);
			}
			free(sys_pages, M_DEVBUF);
			free(pages, M_DEVBUF);
			return (ENOMEM);
		}
		m->oflags &= ~VPO_UNMANAGED;
		sys_pages[i] = m;
	}

	err = bus_dma_tag_create(bus_get_dma_tag(sc->dev),
	    PAGE_SIZE, 0,
	    BUS_SPACE_MAXADDR, BUS_SPACE_MAXADDR, NULL, NULL,
	    rounded, npages, PAGE_SIZE,
	    0, NULL, NULL, &dmat);
	if (err == 0)
		err = bus_dmamap_create(dmat, 0, &dmamap);
	if (err != 0) {
		if (dmat != NULL)
			bus_dma_tag_destroy(dmat);
		for (int i = 0; i < npages; i++) {
			sys_pages[i]->oflags = VPO_UNMANAGED;
			if (vm_page_unwire_noq(sys_pages[i]))
				vm_page_free(sys_pages[i]);
		}
		free(sys_pages, M_DEVBUF);
		free(pages, M_DEVBUF);
		return (err);
	}

	load.pages = pages;
	load.npages = 0;
	load.max = npages;
	load.error = 0;
	{
		struct memdesc mem = memdesc_vmpages(sys_pages, rounded, 0);
		err = bus_dmamap_load_mem(dmat, dmamap, &mem, amd_bo_load_cb,
		    &load, BUS_DMA_NOWAIT);
	}
	if (err != 0 || load.error != 0 || load.npages != npages) {
		if (err == 0 && load.error == 0)
			bus_dmamap_unload(dmat, dmamap);
		bus_dmamap_destroy(dmat, dmamap);
		bus_dma_tag_destroy(dmat);
		for (int i = 0; i < npages; i++) {
			sys_pages[i]->oflags = VPO_UNMANAGED;
			if (vm_page_unwire_noq(sys_pages[i]))
				vm_page_free(sys_pages[i]);
		}
		free(sys_pages, M_DEVBUF);
		free(pages, M_DEVBUF);
		return (err != 0 ? err : (load.error != 0 ? load.error : EIO));
	}

	*sys_out = sys_pages;
	*pages_out = pages;
	*dmat_out = dmat;
	*dmamap_out = dmamap;
	return (0);
}

int
amd_bo_backing_alloc(struct atrium_amd_softc *sc, struct atrium_amd_bo *bo,
    uint64_t size, uint32_t flags)
{
	uint64_t rounded;
	int err, npages;

	if (size == 0 || size > (uint64_t)ATRIUM_AMD_BO_MAX_PAGES * PAGE_SIZE)
		return (EINVAL);
	if ((flags & ~(ATRIUM_GPU_BO_VRAM | ATRIUM_GPU_BO_CPU_ACCESS |
	    ATRIUM_GPU_BO_DCC)) != 0)
		return (EINVAL);
	rounded = round_page(size);
	npages = rounded / PAGE_SIZE;

	if ((flags & ATRIUM_GPU_BO_VRAM) != 0) {
		uint64_t vram_off;
		int alloc_flags = 0;
		bool cpu_access = (flags & ATRIUM_GPU_BO_CPU_ACCESS) != 0;
		bool dcc = (flags & ATRIUM_GPU_BO_DCC) != 0;
		int i;

		if (dcc) {
			if (cpu_access)
				return (EINVAL);
			if (!amd_is_si(sc))
				return (EOPNOTSUPP);
			if (rounded > (uint64_t)ATRIUM_AMD_BO_MAX_PAGES * PAGE_SIZE -
			    (AMD_VRAM_DCC_ALIGN_BYTES - 1))
				return (EINVAL);
			rounded = roundup2(rounded, AMD_VRAM_DCC_ALIGN_BYTES);
			if (rounded > (uint64_t)ATRIUM_AMD_BO_MAX_PAGES * PAGE_SIZE)
				return (EINVAL);
			npages = rounded / PAGE_SIZE;
			alloc_flags |= AMD_VRAM_DCC_ALIGN;
		}

		bo->pages = malloc((size_t)npages * sizeof(bus_addr_t), M_DEVBUF,
		    M_WAITOK | M_ZERO);

		if (cpu_access)
			alloc_flags |= AMD_VRAM_CPU_VISIBLE;

		/* Carve from the device VRAM allocator (base-owned, vram.c):
		 * clean VRAM only, never what another client left behind. */
		if (amd_vram_alloc(sc, rounded, alloc_flags, &vram_off) != 0) {
			free(bo->pages, M_DEVBUF);
			bo->pages = NULL;
			return (ENOMEM);
		}
		if (cpu_access) {
			if (sc->vram.bar_pa == 0 ||
			    vram_off > sc->vram.visible ||
			    rounded > sc->vram.visible - vram_off) {
				amd_vram_free(sc, vram_off, rounded);
				free(bo->pages, M_DEVBUF);
				bo->pages = NULL;
				return (ENOMEM);
			}
			err = vm_phys_fictitious_reg_range(
			    sc->vram.bar_pa + vram_off,
			    sc->vram.bar_pa + vram_off + rounded,
			    VM_MEMATTR_WRITE_COMBINING);
			if (err != 0) {
				amd_vram_free(sc, vram_off, rounded);
				free(bo->pages, M_DEVBUF);
				bo->pages = NULL;
				return (err);
			}
			bo->vram_fict_start = sc->vram.bar_pa + vram_off;
			bo->vram_fict_end = sc->vram.bar_pa + vram_off + rounded;
			bo->cpu_access = 1;
		}
		mtx_lock(&sc->lock);
		sc->bo_count++;
		mtx_unlock(&sc->lock);
		bo->vram = 1;
		bo->dcc = dcc ? 1 : 0;
		bo->npages = npages;
		bo->size = size;
		for (i = 0; i < npages; i++)
			bo->pages[i] = vram_off + (uint64_t)i * PAGE_SIZE;
		return (0);
	}
	if ((flags & ATRIUM_GPU_BO_DCC) != 0)
		return (EINVAL);

	err = amd_bo_alloc_sys_backing(sc, npages, rounded, &bo->sys_pages,
	    &bo->pages, &bo->dmat, &bo->dmamap);
	if (err != 0)
		return (err);
	bo->size = size;
	bo->cpu_access = 1;
	bo->dmamap_loaded = 1;
	bo->npages = npages;

	mtx_lock(&sc->lock);
	sc->bo_count++;
	mtx_unlock(&sc->lock);
	return (0);
}

static void
amd_bo_free_sys_pages_array(struct atrium_amd_softc *sc, int npages,
    vm_page_t *sys_pages, bus_addr_t *pages, bus_dma_tag_t dmat,
    bus_dmamap_t dmamap, int loaded)
{
	if (sys_pages != NULL) {
		if (loaded && dmat != NULL)
			bus_dmamap_unload(dmat, dmamap);
		if (dmat != NULL) {
			bus_dmamap_destroy(dmat, dmamap);
			bus_dma_tag_destroy(dmat);
		}
		for (int i = 0; i < npages; i++) {
			vm_page_t m = sys_pages[i];

			if (m == NULL)
				continue;
			if (m->object != NULL || pmap_page_is_mapped(m)) {
				if (sc != NULL)
					device_printf(sc->dev,
					    "bo: page %d still mapped at free; leaking\n",
					    i);
				continue;
			}
			m->oflags = VPO_UNMANAGED;
			if (vm_page_unwire_noq(m))
				vm_page_free(m);
		}
		free(sys_pages, M_DEVBUF);
	}
	if (pages != NULL)
		free(pages, M_DEVBUF);
}

/*
 * Gap 5 VRAM eviction helper (phase 1): allocate System/GTT pages and copy
 * non-pinned BAR0-visible VRAM into them without mutating `bo` yet. If
 * GPUVM remapping later fails, `amd_bo_migrate_abort` drops the unused
 * System backing while `bo` remains intact in VRAM.
 */
int
amd_bo_migrate_prepare(struct atrium_amd_softc *sc, struct atrium_amd_bo *bo,
    struct amd_bo_migrate *mig)
{
	vm_page_t *sys_pages = NULL;
	bus_addr_t *pages = NULL;
	bus_dma_tag_t dmat = NULL;
	bus_dmamap_t dmamap = NULL;
	struct resource *bar = NULL;
	uint64_t vram_off, rounded;
	int err;

	memset(mig, 0, sizeof(*mig));
	if (!bo->vram || bo->pinned || bo->dcc || bo->npages <= 0 ||
	    bo->pages == NULL)
		return (EINVAL);
	vram_off = bo->pages[0];
	rounded = (uint64_t)bo->npages * PAGE_SIZE;

	if (amd_is_si(sc)) {
		struct amd_gart *gt = amd_si_gart(sc);
		bar = gt != NULL ? gt->vram : NULL;
	}
	if (bar == NULL || vram_off > rman_get_size(bar) ||
	    rounded > rman_get_size(bar) - vram_off)
		return (EOPNOTSUPP);

	err = amd_bo_alloc_sys_backing(sc, bo->npages, rounded, &sys_pages,
	    &pages, &dmat, &dmamap);
	if (err != 0)
		return (err);

	amd_hdp_flush(sc);
	for (int i = 0; i < bo->npages; i++) {
		uint32_t *dst = (uint32_t *)VM_PAGE_TO_DMAP(sys_pages[i]);
		bus_read_region_4(bar, vram_off + (uint64_t)i * PAGE_SIZE,
		    dst, PAGE_SIZE / 4);
	}
	wmb();

	mig->sys_pages = sys_pages;
	mig->pages = pages;
	mig->dmat = dmat;
	mig->dmamap = dmamap;
	mig->vram_off = vram_off;
	mig->npages = bo->npages;
	return (0);
}

/*
 * Gap 5 VRAM eviction helper (phase 2): commit prepared System backing after
 * all GPUVM PTEs have been remapped and TLBs flushed. Returns the old VRAM
 * offset so the caller frees VRAM only after the GPU can no longer touch it.
 */
void
amd_bo_migrate_commit(struct atrium_amd_bo *bo, struct amd_bo_migrate *mig,
    uint64_t *old_vram_off)
{
	bus_addr_t *old_pages = bo->pages;

	if (bo->vram_fict_start < bo->vram_fict_end) {
		vm_phys_fictitious_unreg_range(bo->vram_fict_start,
		    bo->vram_fict_end);
		bo->vram_fict_start = 0;
		bo->vram_fict_end = 0;
	}

	bo->pages = mig->pages;
	bo->sys_pages = (vm_page_t *)mig->sys_pages;
	bo->dmat = (bus_dma_tag_t)mig->dmat;
	bo->dmamap = (bus_dmamap_t)mig->dmamap;
	bo->dmamap_loaded = 1;
	bo->cpu_access = 1;
	bo->vram = 0;
	free(old_pages, M_DEVBUF);
	*old_vram_off = mig->vram_off;
	memset(mig, 0, sizeof(*mig));
}

void
amd_bo_migrate_abort(struct amd_bo_migrate *mig)
{
	if (mig->sys_pages != NULL || mig->pages != NULL) {
		/*
		 * sc is only logged if a page is still mapped, which is
		 * impossible for an aborted migration that never exposed its
		 * sys_pages to mmap.
		 */
		amd_bo_free_sys_pages_array(NULL, mig->npages,
		    (vm_page_t *)mig->sys_pages, mig->pages,
		    (bus_dma_tag_t)mig->dmat, (bus_dmamap_t)mig->dmamap, 1);
	}
	memset(mig, 0, sizeof(*mig));
}

/*
 * amd backend: export a BO as a scanout handle — the absolute VRAM offset +
 * size the display module imports (dma-buf-equivalent). Only VRAM is scannable;
 * System/GTT BOs have no contiguous VRAM offset. Serialized with eviction via
 * amd_rs_bo_export_scanout so a BO cannot migrate concurrently with pinning.
 */
int
amd_export_scanout(struct atrium_amd_bo *bo, uint64_t *vram_offset,
    uint64_t *size)
{
	return (amd_rs_bo_export_scanout(bo, vram_offset, size));
}

/* amd backend: release a BO's backing store and drop the device's BO count.
 * VRAM goes back to the device allocator, which scrubs it before anyone can
 * have it again; we only get here once no queue can still reach it. */
void
amd_bo_backing_free(struct atrium_amd_bo *bo)
{
	struct atrium_amd_softc *sc = bo->sc;

	mtx_lock(&sc->lock);
	sc->bo_count--;
	mtx_unlock(&sc->lock);
	if (bo->vram_fict_start < bo->vram_fict_end) {
		vm_phys_fictitious_unreg_range(bo->vram_fict_start,
		    bo->vram_fict_end);
		bo->vram_fict_start = 0;
		bo->vram_fict_end = 0;
	}
	if (bo->vram && bo->pages != NULL)
		amd_vram_free(sc, bo->pages[0], (uint64_t)bo->npages * PAGE_SIZE);
	if (bo->sys_pages != NULL) {
		if (bo->dmamap_loaded) {
			bus_dmamap_unload(bo->dmat, bo->dmamap);
			bo->dmamap_loaded = 0;
		}
		if (bo->dmat != NULL) {
			bus_dmamap_destroy(bo->dmat, bo->dmamap);
			bus_dma_tag_destroy(bo->dmat);
			bo->dmat = NULL;
		}
		for (int i = 0; i < bo->npages; i++) {
			vm_page_t m = bo->sys_pages[i];

			if (m == NULL)
				continue;
			if (m->object != NULL || pmap_page_is_mapped(m)) {
				if (sc != NULL)
					device_printf(sc->dev,
					    "bo: page %d still mapped at free; leaking\n",
					    i);
				continue;
			}
			m->oflags = VPO_UNMANAGED;
			if (vm_page_unwire_noq(m))
				vm_page_free(m);
		}
		free(bo->sys_pages, M_DEVBUF);
		bo->sys_pages = NULL;
	} else if (bo->kva != NULL) {
		bus_dmamap_unload(bo->dmat, bo->dmamap);
		bus_dmamem_free(bo->dmat, bo->kva, bo->dmamap);
		bo->kva = NULL;
	}
	if (bo->dmat != NULL) {
		bus_dma_tag_destroy(bo->dmat);
		bo->dmat = NULL;
	}
	free(bo->pages, M_DEVBUF);	/* free(NULL) is a no-op */
	bo->pages = NULL;
}

int
amd_bo_xfer_user(struct atrium_amd_bo *bo, uint64_t offset, uint64_t user_ptr,
    uint64_t len, int write)
{
	uint64_t done = 0;

	if (bo->vram || bo->sys_pages == NULL)
		return (EINVAL);
	if (write && atomic_load_acq_int(&bo->sealed) != 0)
		return (EPERM);
	if (offset > bo->size || len > bo->size - offset)
		return (EINVAL);
	while (done < len) {
		uint64_t pos = offset + done;
		int pidx = (int)(pos >> PAGE_SHIFT);
		size_t pgoff = (size_t)(pos & PAGE_MASK);
		size_t chunk = (size_t)MIN(len - done, PAGE_SIZE - pgoff);
		char *kva = (char *)VM_PAGE_TO_DMAP(bo->sys_pages[pidx]) + pgoff;
		int err;

		if (write)
			err = copyin((const void *)(uintptr_t)(user_ptr + done),
			    kva, chunk);
		else
			err = copyout(kva, (void *)(uintptr_t)(user_ptr + done),
			    chunk);
		if (err != 0)
			return (err);
		done += chunk;
	}
	return (0);
}

static int
amd_bo_pg_ctor(void *handle, vm_ooffset_t size __unused,
    vm_prot_t prot __unused, vm_ooffset_t foff __unused,
    struct ucred *cred __unused, u_short *color)
{
	amd_rs_bo_ref(handle);
	*color = 0;
	return (0);
}

static void
amd_bo_pg_dtor(void *handle)
{
	amd_rs_bo_unref(handle);
}

static int
amd_bo_pg_fault(vm_object_t obj, vm_ooffset_t offset, int prot, vm_page_t *mres)
{
	struct atrium_amd_bo *bo = obj->handle;
	vm_pindex_t pidx;
	vm_page_t page;

	if (atomic_load_acq_int(&bo->sealed) != 0 &&
	    (prot & VM_PROT_WRITE) != 0)
		return (VM_PAGER_ERROR);
	pidx = OFF_TO_IDX(offset);
	if (offset < 0 || pidx >= (vm_pindex_t)bo->npages)
		return (VM_PAGER_ERROR);
	if (bo->vram) {
		if (bo->vram_fict_start == 0)
			return (VM_PAGER_ERROR);
		page = PHYS_TO_VM_PAGE(bo->vram_fict_start + (vm_paddr_t)offset);
		if (page == NULL || (page->flags & PG_FICTITIOUS) == 0)
			return (VM_PAGER_ERROR);
	} else {
		if (bo->sys_pages == NULL)
			return (VM_PAGER_ERROR);
		page = bo->sys_pages[pidx];
	}
	if (page == NULL || page->object != NULL)
		return (VM_PAGER_ERROR);
	vm_page_busy_acquire(page, 0);
	vm_page_valid(page);
	if (*mres != NULL)
		vm_page_replace(page, obj, pidx, *mres);
	else if (vm_page_insert(page, obj, pidx) != 0) {
		vm_page_xunbusy(page);
		return (VM_PAGER_ERROR);
	}
	*mres = page;
	return (VM_PAGER_OK);
}

static struct cdev_pager_ops amd_bo_pager_ops = {
	.cdev_pg_ctor = amd_bo_pg_ctor,
	.cdev_pg_dtor = amd_bo_pg_dtor,
	.cdev_pg_fault = amd_bo_pg_fault,
};

void
amd_bo_seal_revoke_writes(struct atrium_amd_bo *bo)
{
	vm_object_t obj;

	atomic_store_rel_int(&bo->sealed, 1);
	obj = cdev_pager_lookup(bo);
	if (obj != NULL) {
		cdev_mgtdev_pager_free_pages(obj);
		vm_object_deallocate(obj);
	}
}

int
amd_rs_bo_mmap(struct atrium_amd_bo *bo, vm_map_t map, vm_offset_t *addr,
    vm_size_t size, vm_prot_t prot, vm_prot_t cap_maxprot, int flags,
    vm_ooffset_t foff, struct thread *td)
{
	vm_prot_t maxprot;
	vm_object_t obj;
	uint64_t bo_bytes;
	int err;

	if (!bo->cpu_access)
		return (ENODEV);
	maxprot = VM_PROT_READ;
	if (atomic_load_acq_int(&bo->sealed) == 0)
		maxprot |= VM_PROT_WRITE;
	maxprot &= cap_maxprot;
	if ((flags & MAP_SHARED) == 0 || (prot & ~maxprot) != 0)
		return (EACCES);
	bo_bytes = (uint64_t)bo->npages * PAGE_SIZE;
	if (foff < 0 || size == 0 || (foff & PAGE_MASK) != 0 ||
	    (size & PAGE_MASK) != 0 || (uint64_t)foff > bo_bytes ||
	    (uint64_t)size > bo_bytes - (uint64_t)foff)
		return (EINVAL);
	obj = cdev_pager_allocate(bo, OBJT_MGTDEVICE, &amd_bo_pager_ops,
	    (vm_ooffset_t)bo_bytes, maxprot, 0, td->td_ucred);
	if (obj == NULL)
		return (ENOMEM);
	err = vm_mmap_object(map, addr, size, prot, maxprot, flags, obj, foff,
	    FALSE, td);
	if (err != 0)
		vm_object_deallocate(obj);
	return (err);
}
