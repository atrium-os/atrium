/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_fe.h — what the Rust front-end (fe/) calls in rdna2_fe.c. Kept
 * free of the softc's layout: fe/sys.h runs it through bindgen.
 *
 * Contracts: `vm`, `bo` and `q` are values these functions returned and
 * have not been freed. Calls on one queue are serialised by the caller
 * (the front-end's lock); VM calls take sc->vm_sx themselves.
 */
#ifndef _RDNA2_FE_H_
#define _RDNA2_FE_H_

#include <sys/types.h>

struct cdev;
struct rdna2_softc;

#define RDNA2_FE_BO_MAX_PAGES	16384u		/* 64 MiB per BO */
#define RDNA2_FE_VA_BASE	0x100000000ull	/* client GPU-VA: 4 GiB */
#define RDNA2_FE_VA_SIZE	(64ull << 30)	/* to 68 GiB */
#define RDNA2_FE_PROT_X		(1ull << 4)	/* PTE bits (rdna2.h) */
#define RDNA2_FE_PROT_R		(1ull << 5)
#define RDNA2_FE_PROT_W		(1ull << 6)

struct rdna2_softc *rdna2_fe_cdev_softc(struct cdev *cdev);
void	*rdna2_fe_state(struct rdna2_softc *sc);
/* Client objects, counted by kind (rdna2_fe_obj). */
#define RDNA2_FE_VM	0u
#define RDNA2_FE_BO	1u
#define RDNA2_FE_QUEUE	2u
#define RDNA2_FE_SYNCOBJ 3u
#define RDNA2_FE_NKINDS	4u
void	rdna2_fe_obj(struct rdna2_softc *sc, u_int kind, int delta);

void	*rdna2_fe_bo_new(struct rdna2_softc *sc, size_t npages);
void	rdna2_fe_bo_free(void *bo);
void	*rdna2_fe_bo_kva(void *bo, size_t i);

void	*rdna2_fe_vm_new(struct rdna2_softc *sc, int *err);
void	rdna2_fe_vm_free(struct rdna2_softc *sc, void *vm);
u_int	rdna2_fe_vm_vmid(void *vm);
int	rdna2_fe_vm_map_bo(struct rdna2_softc *sc, void *vm, uint64_t va,
	    void *bo, size_t n, uint64_t prot);

void	*rdna2_fe_q_new(struct rdna2_softc *sc, int *err);
void	rdna2_fe_q_stop(struct rdna2_softc *sc, void *q);
void	rdna2_fe_q_free(struct rdna2_softc *sc, void *q);
int	rdna2_fe_q_submit(struct rdna2_softc *sc, void *q, uint64_t va,
	    u_int dw, u_int vmid, uint32_t *seq);
bool	rdna2_fe_q_done(void *q, uint32_t seq);
int	rdna2_fe_q_reset(struct rdna2_softc *sc, void *q);
uint32_t rdna2_fe_q_rptr(void *q);
void	rdna2_fe_q_report(struct rdna2_softc *sc, void *q, const char *why);

uint64_t rdna2_fe_irqs(struct rdna2_softc *sc, int *msi);
int	rdna2_fe_ticks(void);
int	rdna2_fe_hz(void);

int	rdna2_fe_start(struct rdna2_softc *sc);
int	rdna2_fe_stop(struct rdna2_softc *sc);
void	rdna2_fe_kick(struct rdna2_softc *sc, uint32_t fault_vmids);

#endif
