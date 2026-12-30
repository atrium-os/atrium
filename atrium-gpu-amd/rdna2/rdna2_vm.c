/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_vm.c — per-process GPU address spaces on the RDNA2 iGPU (stage 5a,
 * docs/spec/atrium-gpu-amd-rdna2.md): a VMID from 1-15, a 48-bit VA space
 * with four levels of tables (PDB2 47:39, PDB1 38:30, PDB0 29:21, PTB
 * 20:12; amdgpu's 48-bit layout with block size 9), and that VMID's context
 * on both hubs (gfxhub_v2_1_setup_vmid_config, mmhub_v2_3 alike, MIT).
 *
 * The tables live in the carve-out, as amdgpu keeps them in VRAM, in a pool
 * of 4 KiB pages handed out from a bitmap; a PDE holds the page's physical
 * address (FB_OFFSET-based, as gmc_v10_0_get_vm_pde makes it) with VALID.
 * Leaf PTEs map system pages: valid, system, snooped, UC, and the R/W/X
 * the caller asks for.
 *
 * Callers serialise: one VM operation at a time on a softc.
 */
#include "rdna2.h"

/* Carve-out pool for page tables: after the TMR (128-138 MiB). */
#define PT_POOL_OFF		(160u << 20)
#define PT_POOL_PAGES		8192u		/* 32 MiB */
#define PT_ENTRIES		512u
#define VM_LEVELS		4u
#define VM_MAX_PFN		(1ull << 36)	/* 48-bit VA */

#define PDE_VALID		(1ull << 0)
#define PTE_VALID		(1ull << 0)
#define PTE_SYSTEM		(1ull << 1)
#define PTE_SNOOPED		(1ull << 2)
/*
 * Leaf pages are MTYPE NC (0), as amdgpu maps GTT and APU memory: GL2
 * caches them. GL2 is physically tagged and shared by every VMID, so the
 * kernel keeps it honest for clients: an ACQUIRE_MEM (GL2 written back and
 * invalidated) before every client IB on every queue, a write-back after
 * every one (the fence's RELEASE_MEM, or SDMA's GCR_REQ), and a GL2
 * write-back and invalidate before a client page goes back to the system
 * (rdna2_fe.c fe_gl2_sync). UC (3) made the depth test non-deterministic on
 * gfx1036 (the DB kept farther fragments at random pixels).
 */
#define PTE_MTYPE_NV10_NC	(0ull << 48)
#define PTE_MTYPE_NV10_UC	(3ull << 48)
#define PTE_ADDR_MASK		0x0000fffffffff000ull

static uint64_t
pt_off(u_int page)
{
	return (PT_POOL_OFF + (uint64_t)page * PAGE_SIZE);
}

static int
pt_alloc(struct rdna2_softc *sc, u_int *page)
{
	int bit;

	bit_ffc(sc->pt_used, PT_POOL_PAGES, &bit);
	if (bit < 0)
		return (ENOMEM);
	bit_set(sc->pt_used, bit);
	sc->pt_live++;
	bus_set_region_4(sc->vram, pt_off(bit), 0, PAGE_SIZE / 4);
	*page = (u_int)bit;
	return (0);
}

static void
pt_free(struct rdna2_softc *sc, u_int page)
{
	if (page >= PT_POOL_PAGES || !bit_test(sc->pt_used, page)) {
		device_printf(sc->dev, "vm: PT page %u freed but not in use; "
		    "kept\n", page);
		return;
	}
	bit_clear(sc->pt_used, page);
	sc->pt_live--;
}

static uint64_t
pt_read(struct rdna2_softc *sc, u_int page, u_int i)
{
	return (bus_read_8(sc->vram, pt_off(page) + (uint64_t)i * 8));
}

static void
pt_write(struct rdna2_softc *sc, u_int page, u_int i, uint64_t v)
{
	bus_write_8(sc->vram, pt_off(page) + (uint64_t)i * 8, v);
}

/* The pool page a PDE points at. */
static bool
pde_page(struct rdna2_softc *sc, uint64_t pde, u_int *page)
{
	uint64_t pa = pde & PTE_ADDR_MASK, base = sc->fb_pa + PT_POOL_OFF;

	if ((pde & PDE_VALID) == 0 || pa < base ||
	    pa >= base + (uint64_t)PT_POOL_PAGES * PAGE_SIZE)
		return (false);
	*page = (u_int)((pa - base) >> PAGE_SHIFT);
	return (true);
}

static uint64_t
page_pde(struct rdna2_softc *sc, u_int page)
{
	return ((sc->fb_pa + pt_off(page)) | PDE_VALID);
}

int
rdna2_vm_init(struct rdna2_softc *sc)
{
	if (rman_get_size(sc->vram) < pt_off(PT_POOL_PAGES))
		return (ENOSPC);
	if (sc->pt_used == NULL)
		sc->pt_used = bit_alloc(PT_POOL_PAGES, M_DEVBUF, M_WAITOK);
	sc->vmids_used = 1;	/* VMID 0 is the kernel's */
	return (rdna2_gds_close(sc));
}

static void	vmid_release(struct rdna2_softc *sc, u_int v);

void
rdna2_vm_fini(struct rdna2_softc *sc)
{
	u_int v;

	/* The hubs and bus mastering are off: nothing walks a table now. */
	for (v = 1; v < 16 && sc->pt_used != NULL; v++)
		if ((sc->vmids_dead & (1u << v)) != 0)
			vmid_release(sc, v);
	if (sc->pt_used != NULL && sc->pt_live == 0) {
		free(sc->pt_used, M_DEVBUF);
		sc->pt_used = NULL;
	}
	if (sc->pt_live != 0)
		device_printf(sc->dev, "vm: %u page-table pages still live\n",
		    sc->pt_live);
}

/*
 * A VM's context covers [0, end) (end 0: the whole 48-bit range). The
 * hubs fault an access past its end on the range check, before any page
 * table or aperture: so a client's context ends where its arena does,
 * and an address beyond (the carve-out's MC addresses among them) is no
 * address of the client's at all.
 */
int
rdna2_vm_create(struct rdna2_softc *sc, struct rdna2_vm *vm, uint64_t end)
{
	u_int v;
	int err;

	if (!sc->gmc_on || sc->pt_used == NULL)
		return (ENXIO);
	for (v = 1; v < 16; v++)
		if ((sc->vmids_used & (1u << v)) == 0)
			break;
	if (v == 16)
		return (EBUSY);
	if ((err = pt_alloc(sc, &vm->root)) != 0)
		return (err);
	vm->vmid = v;
	vm->pages = 1;
	sc->vmids_used |= 1u << v;
	sc->vmid_root[v] = vm->root;
	sc->vmid_last[v] = end == 0 || (end >> PAGE_SHIFT) > VM_MAX_PFN ?
	    VM_MAX_PFN - 1 : (end >> PAGE_SHIFT) - 1;
	rdna2_hub_ctx_set(sc, v, page_pde(sc, vm->root), sc->vmid_last[v]);
	rdna2_cp_vmid_init(sc, v);
	return (rdna2_vm_flush(sc, vm));
}

/* Free every table under `page` at `level` (0 = root), then the page. */
static void
free_level(struct rdna2_softc *sc, u_int page, u_int level)
{
	u_int i, child;

	if (level + 1 < VM_LEVELS) {
		for (i = 0; i < PT_ENTRIES; i++)
			if (pde_page(sc, pt_read(sc, page, i), &child))
				free_level(sc, child, level + 1);
	}
	pt_free(sc, page);
}

/* A VMID nothing can hold a translation of any more, and its tables. */
static void
vmid_release(struct rdna2_softc *sc, u_int v)
{
	free_level(sc, sc->vmid_root[v], 0);
	sc->vmids_used &= ~(1u << v);
	sc->vmids_dead &= ~(1u << v);
	sc->vmid_root[v] = 0;
}

/* What `vmid`'s page table base registers hold; 0: no live VM has it. */
uint64_t
rdna2_vm_pd(struct rdna2_softc *sc, u_int vmid)
{
	if (vmid == 0 || vmid >= 16 ||
	    (sc->vmids_used & ~sc->vmids_dead & (1u << vmid)) == 0)
		return (0);
	return (page_pde(sc, sc->vmid_root[vmid]));
}

void
rdna2_vm_destroy(struct rdna2_softc *sc, struct rdna2_vm *vm)
{
	if (vm->vmid == 0)
		return;
	rdna2_hub_ctx_set(sc, vm->vmid, 0, 0);
	if (rdna2_vm_flush(sc, vm) == 0)
		vmid_release(sc, vm->vmid);
	else {
		/* The hubs may still walk its tables: rdna2_vm_restore. */
		sc->vmids_dead |= 1u << vm->vmid;
		device_printf(sc->dev, "vm: VMID %u and its tables are kept "
		    "until a GPU reset\n", vm->vmid);
	}
	vm->vmid = 0;
	vm->pages = 0;
}

/*
 * Map one 4 KiB system page at `va`. Tables on the way are made as needed.
 * The caller flushes (rdna2_vm_flush) once it has mapped what it wants.
 */
int
rdna2_vm_map(struct rdna2_softc *sc, struct rdna2_vm *vm, uint64_t va,
    vm_paddr_t pa, uint64_t prot)
{
	u_int level, page = vm->root, idx, child;
	uint64_t e;
	int err;

	if (vm->vmid == 0 || (va & PAGE_MASK) != 0 || (pa & PAGE_MASK) != 0 ||
	    (va >> PAGE_SHIFT) >= VM_MAX_PFN || (pa & ~PTE_ADDR_MASK) != 0 ||
	    (prot & ~(RDNA2_VM_R | RDNA2_VM_W | RDNA2_VM_X | RDNA2_VM_UC)) != 0)
		return (EINVAL);
	for (level = 0; level + 1 < VM_LEVELS; level++) {
		idx = (u_int)(va >> (39 - 9 * level)) & (PT_ENTRIES - 1);
		e = pt_read(sc, page, idx);
		if (!pde_page(sc, e, &child)) {
			if ((err = pt_alloc(sc, &child)) != 0)
				return (err);
			vm->pages++;
			pt_write(sc, page, idx, page_pde(sc, child));
		}
		page = child;
	}
	idx = (u_int)(va >> PAGE_SHIFT) & (PT_ENTRIES - 1);
	if ((sc->inject & RDNA2_INJECT_VM_UC) != 0)
		prot |= RDNA2_VM_UC;
	pt_write(sc, page, idx, (uint64_t)pa | PTE_VALID | PTE_SYSTEM |
	    PTE_SNOOPED | ((prot & RDNA2_VM_UC) != 0 ? PTE_MTYPE_NV10_UC :
	    PTE_MTYPE_NV10_NC) | (prot & ~RDNA2_VM_UC));
	return (0);
}

/* Clear the PTE at `va` (tables stay until the VM goes). */
int
rdna2_vm_unmap(struct rdna2_softc *sc, struct rdna2_vm *vm, uint64_t va)
{
	u_int level, page = vm->root, idx;

	if (vm->vmid == 0 || (va & PAGE_MASK) != 0 ||
	    (va >> PAGE_SHIFT) >= VM_MAX_PFN)
		return (EINVAL);
	for (level = 0; level + 1 < VM_LEVELS; level++) {
		idx = (u_int)(va >> (39 - 9 * level)) & (PT_ENTRIES - 1);
		if (!pde_page(sc, pt_read(sc, page, idx), &page))
			return (ENOENT);
	}
	pt_write(sc, page, (u_int)(va >> PAGE_SHIFT) & (PT_ENTRIES - 1), 0);
	return (0);
}

int
rdna2_vm_flush(struct rdna2_softc *sc, struct rdna2_vm *vm)
{
	return (rdna2_hub_flush_vmid(sc, vm->vmid));
}

/*
 * After a GFX reset: GDS closed to clients, every live VMID's context on
 * both hubs and its SH_MEM apertures again, then a flush of each. The tables themselves are
 * in the carve-out, which the reset leaves alone. vm_sx held.
 */
int
rdna2_vm_restore(struct rdna2_softc *sc)
{
	struct rdna2_vm vm;
	u_int v;
	int err;

	sx_assert(&sc->vm_sx, SA_XLOCKED);
	err = rdna2_gds_close(sc);
	for (v = 1; v < 16; v++) {
		if ((sc->vmids_used & (1u << v)) == 0)
			continue;
		if ((sc->vmids_dead & (1u << v)) != 0) {
			rdna2_hub_ctx_set(sc, v, 0, 0);
			if (rdna2_hub_flush_vmid(sc, v) == 0)
				vmid_release(sc, v);
			else
				err = EIO;
			continue;
		}
		rdna2_hub_ctx_set(sc, v, page_pde(sc, sc->vmid_root[v]),
		    sc->vmid_last[v]);
		rdna2_cp_vmid_init(sc, v);
		vm.vmid = v;
		vm.root = sc->vmid_root[v];
		if (rdna2_vm_flush(sc, &vm) != 0)
			err = EIO;
	}
	return (err);
}
