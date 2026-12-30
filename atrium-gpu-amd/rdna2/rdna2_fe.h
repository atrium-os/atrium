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

#define RDNA2_FE_BO_MAX_PAGES	65536u		/* 256 MiB per BO, the backend's largest image */
#define RDNA2_FE_VA_BASE	0x100000000ull	/* client GPU-VA: 4 GiB */
#define RDNA2_FE_VA_SIZE	(64ull << 30)	/* to 68 GiB */
#define RDNA2_FE_PROT_X		(1ull << 4)	/* PTE bits (rdna2.h) */
#define RDNA2_FE_PROT_R		(1ull << 5)
#define RDNA2_FE_PROT_W		(1ull << 6)

struct rdna2_softc *rdna2_fe_cdev_softc(struct cdev *cdev);
int	rdna2_fe_priv_driver(void);	/* priv_check(curthread, PRIV_DRIVER) */
int	rdna2_fe_broker_lease_set(struct rdna2_softc *sc);
int	rdna2_fe_broker_lease_check(struct rdna2_softc *sc);
int	rdna2_fe_compositor_lease_check_cur(struct rdna2_softc *sc);
int	rdna2_fe_compositor_lease_check_target(struct rdna2_softc *sc,
	    int32_t jail_id, uint32_t owner_uid);
int	rdna2_fe_is_compositor_jail(struct rdna2_softc *sc, int32_t jail_id);
uint64_t rdna2_fe_monotonic_ns(void);
uint64_t rdna2_fe_ban_until_ns(struct rdna2_softc *sc, int32_t jail,
	    uint32_t uid);
int	rdna2_fe_resp_lease_acquire(struct rdna2_softc *sc, uint64_t lease_id,
	    uint32_t ttl_ms);
void	rdna2_fe_resp_lease_release(struct rdna2_softc *sc, uint64_t lease_id);
/* 1 when the file this ioctl runs on was opened, for writing, by the caller's
 * real uid: devfs checked that uid against the node's owner and mode then. */
int	rdna2_fe_caller_opened_rw(void);
int32_t	rdna2_fe_cur_jail(void);
uint32_t rdna2_fe_cur_ruid(void);
void	*rdna2_fe_state(struct rdna2_softc *sc);
/* Client objects, counted by kind (rdna2_fe_obj). */
#define RDNA2_FE_VM	0u
#define RDNA2_FE_BO	1u
#define RDNA2_FE_QUEUE	2u
#define RDNA2_FE_SYNCOBJ 3u
#define RDNA2_FE_CLIENT	4u	/* minted client fds */
#define RDNA2_FE_NKINDS	5u
void	rdna2_fe_obj(struct rdna2_softc *sc, u_int kind, int delta);

void	*rdna2_fe_bo_new(struct rdna2_softc *sc, size_t npages);
void	rdna2_fe_bo_free(void *bo);
int	rdna2_fe_free_batch(struct rdna2_softc *sc, int begin);
bool	rdna2_fe_cache_isolated(struct rdna2_softc *sc);
int	rdna2_fe_gl2_sync(struct rdna2_softc *sc);
int	rdna2_gl2_selftest(struct rdna2_softc *sc);
void	*rdna2_fe_bo_kva(void *bo, size_t i);
/*
 * fo_mmap's arguments (vm_map_t, vm_offset_t *, ..., struct thread *).
 * `keep` is one reference on the BO's Rust owner, which the mapping holds
 * until its last unmap (dropped here on failure); `maxprot` is the most
 * the fd allows, already narrowed by the caller's capability limit.
 */
int	rdna2_fe_bo_mmap(void *bo, void *keep, void *map, void *addr,
	    size_t size, int prot, int maxprot, int flags, int64_t foff,
	    void *td);
/* In fe/vm.rs: drop a mapping's reference on a BO's owner. */
void	rdna2_rs_keep_drop(void *keep);

void	*rdna2_fe_vm_new(struct rdna2_softc *sc, int *err);
void	rdna2_fe_vm_free(struct rdna2_softc *sc, void *vm);
u_int	rdna2_fe_vm_vmid(void *vm);
int	rdna2_fe_vm_map_bo(struct rdna2_softc *sc, void *vm, uint64_t va,
	    void *bo, size_t n, uint64_t prot);

/* gfx: the graphics queue (one per device, EBUSY while taken). */
/*
 * blame, uid: the jail and uid a reset this queue causes is charged to
 * (0 and 0xffffffff: none, a kernel or client-node queue).
 */
/*
 * vmid: its VM's, the same for the queue's whole life.
 * owner_kind, owner: who the queue's work is for (fe/vm.rs Vm::owner). With exclusivity
 * on (sc->excl), only one owner's shader queues are live at once: another
 * owner waits up to RDNA2_EXCL_WAIT_MS, then gets EUSERS. With turns on
 * (sc->turns) every owner's may be, and their work takes turns. The kind is
 * the kernel's word for how the client came in, never the client's: turns
 * take EXCL_NODE for the compositor.
 */
void	*rdna2_fe_q_new(struct rdna2_softc *sc, bool gfx, uint32_t vmid,
	    int32_t blame, uint32_t uid, uint32_t owner_kind, uint64_t owner, int *err);
#define	RDNA2_FE_EXCL_MINTED	1	/* owner: jail << 32 | uid */
#define	RDNA2_FE_EXCL_NODE	2	/* owner: the VM maker's jail << 32 | ruid */
/*
 * The jail or uid owed a GPU reset in the last minute (no new queue or
 * client), or with `mint`, mints are paused after too many charged resets.
 */
bool	rdna2_fe_banned(struct rdna2_softc *sc, int32_t jail, uint32_t uid,
	    bool mint);
bool	rdna2_fe_gfx_on(struct rdna2_softc *sc);
void	rdna2_fe_q_stop(struct rdna2_softc *sc, void *q);
void	rdna2_fe_q_free(struct rdna2_softc *sc, void *q);
int	rdna2_fe_q_submit(struct rdna2_softc *sc, void *q, uint64_t va,
	    u_int dw, u_int vmid, uint32_t *seq);
int	rdna2_fe_q_state(struct rdna2_softc *sc, void *q, uint32_t seq);
int	rdna2_fe_q_reset(struct rdna2_softc *sc, void *q);
uint32_t rdna2_fe_q_rptr(struct rdna2_softc *sc, void *q);
void	rdna2_fe_q_report(struct rdna2_softc *sc, void *q, const char *why);
/*
 * Turns (rdna2_turn.c). waiting: submission `seq` was not written yet, so it
 * can't hang. overrun: the queue's work ran past its turn's limit while
 * others waited, and is to be killed as hung. false with turns off.
 */
bool	rdna2_fe_q_waiting(struct rdna2_softc *sc, void *q, uint32_t seq);
bool	rdna2_fe_q_overrun(struct rdna2_softc *sc, void *q);
/* The hang check found it hung, and is about to reset it. */
void	rdna2_fe_q_hung(struct rdna2_softc *sc, void *q);

/*
 * Copy queues (SDMA0). The IB windows sit below the client arena; one per
 * copy queue, RDNA2_FE_CQ_IBS slots of RDNA2_FE_CQ_IB_BYTES each.
 */
#define RDNA2_FE_CQ_VA		0xc0000000ull
#define RDNA2_FE_CQ_MAX		16u		/* copy queues per device */
#define RDNA2_FE_CQ_IBS		32u		/* >= pending per queue */
#define RDNA2_FE_CQ_IB_BYTES	8192u
#define RDNA2_FE_CQ_BYTES	(RDNA2_FE_CQ_IBS * RDNA2_FE_CQ_IB_BYTES)
#define RDNA2_FE_CQ_PAGES	64u		/* CQ_BYTES / 4 KiB */
struct atrium_gpu_copy_op;
bool	rdna2_fe_copy_on(struct rdna2_softc *sc);
bool	rdna2_fe_copy_unchecked(struct rdna2_softc *sc);
void	*rdna2_fe_cq_new(struct rdna2_softc *sc, void *vm, int32_t blame,
	    uint32_t uid, int *err);	/* blame, uid: as rdna2_fe_q_new */
int	rdna2_fe_cq_submit(struct rdna2_softc *sc, void *q,
	    const struct atrium_gpu_copy_op *ops, u_int nops, u_int vmid,
	    uint32_t *seq);
uint32_t rdna2_fe_vmid_faults(struct rdna2_softc *sc, u_int vmid);
#define RDNA2_FE_CQ_PENDING	0
#define RDNA2_FE_CQ_DONE	1
#define RDNA2_FE_CQ_DEAD	2
#define RDNA2_FE_CQ_SPARED	3	/* dead by a reset its account did not owe */
void	rdna2_fe_spared(struct rdna2_softc *sc);	/* one such job failed: count */
int	rdna2_fe_cq_state(struct rdna2_softc *sc, void *q, uint32_t seq);
int	rdna2_fe_cq_hang(struct rdna2_softc *sc, void *q, uint32_t head);
void	rdna2_fe_cq_stop(struct rdna2_softc *sc, void *q, bool charge);

/* A settle wait (fe/queue.rs): the engine's progress, in 1 ms steps. */
#define	RDNA2_FE_SETTLE_MS	30000	/* the cap */
#define	RDNA2_FE_STALL_MS	1000	/* stuck: no progress this long */
/*
 * At the cap, the ring head's owner is charged only if that one submission
 * has been the head this long: a 256 MiB submission takes well under it at
 * any working rate. Shorter (the head kept changing: everything moved, if
 * slowly, say with graphics using the bandwidth), the reset is uncharged.
 */
#define	RDNA2_FE_HEAD_MS	10000
struct rdna2_fe_wait {
	uint32_t	last;		/* SDMA0 read pointer */
	uint32_t	stall_ms;	/* since it last moved */
	uint32_t	total_ms;
};
void	rdna2_fe_wait_begin(struct rdna2_softc *sc, struct rdna2_fe_wait *w);
bool	rdna2_fe_wait_tick(struct rdna2_softc *sc, struct rdna2_fe_wait *w);
uint32_t rdna2_fe_sdma_stuck(struct rdna2_softc *sc);
uint32_t rdna2_fe_head_ms(struct rdna2_softc *sc);
void	rdna2_fe_cq_free(struct rdna2_softc *sc, void *q);

uint64_t rdna2_fe_irqs(struct rdna2_softc *sc, int *msi);
int	rdna2_fe_ticks(void);
int	rdna2_fe_hz(void);

int	rdna2_fe_start(struct rdna2_softc *sc);
int	rdna2_fe_stop(struct rdna2_softc *sc);
void	rdna2_fe_kick(struct rdna2_softc *sc, uint32_t fault_vmids);

#endif
