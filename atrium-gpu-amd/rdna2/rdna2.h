/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2.h — atrium_gpu_amd_rdna2.ko: the RDNA2 iGPU (GC 10.3) driver's softc
 * and register access. Nothing here is shared with the RDNA4 modules.
 */
#ifndef _ATRIUM_GPU_AMD_RDNA2_H_
#define _ATRIUM_GPU_AMD_RDNA2_H_

#include <sys/param.h>
#include <sys/queue.h>
#include <sys/systm.h>
#include <sys/bus.h>
#include <sys/kernel.h>
#include <sys/lock.h>
#include <sys/malloc.h>
#include <sys/bitstring.h>
#include <sys/mutex.h>
#include <sys/module.h>
#include <sys/rman.h>
#include <sys/callout.h>
#include <sys/_task.h>
#include <sys/taskqueue.h>
#include <sys/sx.h>
#include <machine/bus.h>
#include <machine/resource.h>
#include <dev/pci/pcireg.h>
#include <dev/pci/pcivar.h>

#include "rdna2_fe.h"

/*
 * MEC1's pipes, and the most queues a pipe any GC in rdna2_hq_queues' table
 * has. gfx10.3 has 4, not gfx10.1's 8: with pipe 0 queue 4 the HQD would not
 * drain, and pipe 3 queue 7 never took ACTIVE (runs igpu-20261225T080932Z and
 * igpu-20261227T154730Z-turns).
 */
#define RDNA2_HQ_PIPES	4
#define RDNA2_HQ_QUEUES	4
/* The graphics queue's slot, after MEC1's (rdna2_hq.c). */
#define RDNA2_HQ_GFX_SLOT	(RDNA2_HQ_PIPES * RDNA2_HQ_QUEUES)
#define RDNA2_HQ_SLOTS		(RDNA2_HQ_GFX_SLOT + 1)
/*
 * Virtual graphics queues (rdna2_fe.c), numbered after the hardware's slots:
 * more than there are client VMIDs is no use.
 */
#define RDNA2_VQ_N		16
#define RDNA2_HQ_ALL		(RDNA2_HQ_SLOTS + RDNA2_VQ_N)

#define RDNA2_IP_NBASE	8
/* Same layout as rs/ipinfo.rs IpVer / IpInfo (filled by rdna2_rs.rs). */
struct rdna2_ip_ver {
	uint8_t		present;
	uint8_t		major, minor, rev;
	uint8_t		nbase;
	uint32_t	base[RDNA2_IP_NBASE];	/* dword segment bases */
};
struct rdna2_ip_info {
	struct rdna2_ip_ver gc, mp0, mp1, sdma0, mmhub, osssys, hdp, nbif, dmu, vcn;
	struct rdna2_ip_ver smuio;
	uint32_t	nips;
};
int	atrium_rdna2_discovery_parse(const uint8_t *bin, size_t len,
	    struct rdna2_ip_info *out);			/* Rust, rdna2_rs.rs */
/* Same layout as rs/discovery.rs GcInfo: the GC table, unharvested. */
struct rdna2_gc_info {
	uint16_t	version_minor;
	uint32_t	num_se, num_wgp0_per_sa, num_wgp1_per_sa, num_rb_per_se;
	uint32_t	num_gprs;	/* VGPRs a SIMD lane */
	uint32_t	wave_size, max_waves_per_simd;
	uint32_t	lds_size_kib;	/* a CU's */
	uint32_t	num_sa_per_se;
};
int	atrium_rdna2_gc_info(const uint8_t *bin, size_t len,
	    struct rdna2_gc_info *out);			/* Rust, rdna2_rs.rs */
int	atrium_rdna2_psp_toc(const uint8_t *bin, size_t len, uint32_t *off,
	    uint32_t *size);				/* Rust, rdna2_rs.rs */
/* Same layout as rs/fw.rs IpImage. */
struct rdna2_ip_image {
	uint32_t	fw_type;	/* psp_gfx_fw_type */
	uint32_t	offset;		/* in the file */
	uint32_t	size;
};
#define RDNA2_GFX10_MAX_IMAGES	6
int	atrium_rdna2_gfx10_plan(uint32_t kind, const uint8_t *bin, size_t len,
	    struct rdna2_ip_image *out, size_t max);	/* Rust, rdna2_rs.rs */

/*
 * A copy queue's place on the shared SDMA0 ring (rdna2_fe.c), kept under
 * sdma_mtx. An engine reset makes the queue's unlanded submissions,
 * [dead_lo, dead_hi], fail; the queue itself runs on.
 */
struct rdna2_cq_track {
	uint32_t	last;		/* newest submission's sequence */
	bool		any;		/* `last` is set */
	bool		dead;		/* [dead_lo, dead_hi] is set */
	uint32_t	dead_lo, dead_hi;
	/*
	 * `owes`: the next reset is this queue's own account's doing. The
	 * newest reset that was not dropped [spare_lo, spare_hi], which reads
	 * RDNA2_FE_CQ_SPARED, not DEAD.
	 */
	int32_t		blame;		/* the queue's, fixed when made */
	uint32_t	blame_uid;
	bool		owes, spare;
	uint32_t	spare_lo, spare_hi;
};

/*
 * Events (rdna2_kill_note) in which an account's hung queues were killed
 * that are free a minute. Kills within RDNA2_KILL_EVENT of an event's first
 * are that event: less than a graphics queue's close gives its work
 * (GQ_CLOSE_MS), so two of those are never one.
 */
#define RDNA2_KILL_FREE		3
#define RDNA2_KILL_EVENT	(900 * SBT_1MS)

/* A client's job that waits for its turn (rdna2_turn.c). */
#define RDNA2_WAIT_N		32	/* as fe/queue.rs MAX_PENDING */
struct rdna2_wait {
	uint64_t	va;
	uint32_t	dw;
	u_int		vmid;
	sbintime_t	at;		/* when it began to wait */
	uint64_t	no;		/* its place in the order of arrival */
};

struct rdna2_softc {
	device_t		dev;
	struct resource		*regs;		/* BAR5, the register file */
	int			regs_rid;
	struct rdna2_ip_info	ip;
	struct rdna2_gc_info	gcinfo;		/* gcinfo_ok: the table was read */
	bool			gcinfo_ok;
	uint32_t		vram_mib;	/* RCC_CONFIG_MEMSIZE */
	/* NBIO's indirect pair (bytes in BAR5) for registers past BAR5. */
	bus_size_t		pcie_index, pcie_data;
	bool			indirect_ok;	/* pair passed its self-check */
	struct mtx		ind_mtx;	/* serialises the indirect pair */
	struct resource		*vram;		/* BAR0, the carve-out window */
	struct resource		*doorbell;	/* BAR2, the doorbells */
	int			doorbell_rid;
	bool			db_on;		/* MEC queues ring doorbells */
	int			vram_rid;
	uint64_t		fb_mc;		/* MC address of carve-out byte 0 */
	uint64_t		fb_pa;		/* its system physical address */
	bool			psp_ring;	/* our KM ring exists on the PSP */
	uint32_t		psp_fence;
	uint32_t		tmr_size;	/* from LOAD_TOC */
	bool			tmr_set;	/* SETUP_TMR accepted */
	bool			gfx_loaded;	/* LOAD_IP_FW reached GFX */
	/* Stage 3 (rdna2_gmc.c): GART on both hubs, IH ring 0. */
	bool			gmc_on;
	uint64_t		fb_end;		/* last MC byte of the carve-out */
	uint64_t		gart_start, gart_end, gart_pd;
	void			*dummy;		/* fault default page */
	vm_paddr_t		dummy_pa;
	void			*ih_ring;	/* RDNA2_IH_SIZE + wptr page */
	vm_paddr_t		ih_pa;
	uint32_t		ih_rptr;	/* bytes */
	bool			ih_on;
	/* The last UTCL2 page-fault entry rdna2_ih_drain saw. */
	uint32_t		ih_fault_vmid;
	uint64_t		ih_fault_page;
	u_int			ih_faults;	/* UTCL2 entries seen */
	uint32_t		vmid_faults[16]; /* the same, per VMID */
	struct mtx		ih_mtx;		/* the IH read side */
	u_int			ih_eops;	/* CP end-of-pipe entries seen */
	u_int			ih_entries;	/* all entries seen */
	u_int			ih_sdma_traps;	/* SDMA0 TRAP entries seen */
	struct mtx		hq_mtx;		/* MEC enable, GRBM_GFX_CNTL */
	bool			mec_on;
	u_int			safe_depth;	/* rdna2_rlc_safe_mode; hq_mtx */
	uint32_t		hq_slots;	/* client queues (rdna2_fe.c) */
	struct rdna2_hq		*hq_live[RDNA2_HQ_ALL];
	/*
	 * The graphics side (rdna2_hq.c): the ME runs (me_on), the KIQ that
	 * maps its queue, the clear-state page RLC_CSIB names (kept until
	 * detach), one graphics queue at a time (gq_owner), and whether its
	 * HQD would not stop (gq_bad: a GPU reset is owed).
	 */
	bool			me_on;
	struct rdna2_hq		*kiq;
	void			*csb_page;
	struct rdna2_hq		*gq_owner;
	bool			gq_bad;
	/*
	 * Sharing (kenv hw.atrium_rdna2.gfx_share at attach only, read-only
	 * sysctl gfx_share; off by default, untested): client graphics queues are virtual queues on one kernel
	 * ring, gq_ring, made for the first client and kept until detach;
	 * gq_making while it is made. gq_vslots: the virtual queues' slots in
	 * use, bit 0 slot RDNA2_HQ_SLOTS. hq_mtx.
	 */
	bool			gq_share;
	uint32_t		gq_vslots;
	/*
	 * The switch sequence (rdna2_switch.c), made at attach; switch_dw 0:
	 * there is none, so no virtual queue. gq_valid: the ring's state is
	 * what gq_kind, gq_state_owner's last job left; else the sequence goes
	 * before the next job. hq_mtx.
	 */
	void			*switch_page;
	u_int			switch_dw;
	void			*ce_page;	/* rdna2_ce_prepare; ce_dw 0: none */
	u_int			ce_dw;
	u_int			switches;	/* sequences written */
	bool			gq_valid;
	uint32_t		gq_kind;
	uint64_t		gq_state_owner;
	/*
	 * Whose work the ring ran last: a switch sequence that hangs met what
	 * that client left, and is charged to it. 0: nobody's since the ring
	 * was made or the GPU reset. hq_mtx.
	 */
	int32_t			gq_blame;
	uint32_t		gq_blame_uid;
	u_int			switch_hangs;	/* sequences that stuck the ring */
	bool			clean_gds;	/* kenv clean_gds, at attach */
	/*
	 * GDS holds what was there before attach or a GPU reset, because the job
	 * that zeroes it failed (gds_owed). With clean_gds the next clean does
	 * it, or fails. Without, the job is tried once more at the next handover,
	 * and after a second failure never again (gds_zero_bad), unless a client
	 * may have a range (gds_reach): then no handover until it works.
	 */
	bool			gds_owed;
	bool			gds_zero_bad;
	bool			gds_reach;	/* a client VMID may have a GDS range */
	u_int			gds_zero_failed;
	/*
	 * One owner on the shader cores at a time (rdna2_fe.c, sysctl excl, on
	 * by default): excl_owner holds excl_n live client shader queues. hq_mtx.
	 */
	bool			excl;
	/*
	 * Turns (rdna2_turn.c; kenv hw.atrium_rdna2.turns at attach, off by
	 * default): every owner may hold queues, one owner's work runs at a
	 * time. turn_valid: the cores hold turn_kind, turn_owner's leftovers
	 * only. hq_mtx.
	 */
	bool			turns;
	u_int			turn_ms, turn_comp_ms;	/* the limits */
	u_int			turn_test;	/* RDNA2_TURN_TEST_* */
	bool			turn_valid;
	uint32_t		turn_kind;
	uint64_t		turn_owner;
	uint64_t		turn_acct;	/* whose the last turn was */
	uint64_t		turn_no, turn_jobs;
	sbintime_t		turn_since;	/* this holder's work began */
	sbintime_t		turn_moved;	/* and last moved on */
	uint32_t		turn_landed;
	u_int			turn_handovers, turn_us_last, turn_us_max;
	u_int			turn_overruns;	/* queues past the limit */
	u_int			turn_overlap;	/* two owners' work at once */
	u_int			turn_foreign;	/* kills with others' work on */
	/* The last jobs written, slot turn_no % RDNA2_TURN_LOG (turn_log). */
	struct rdna2_turn_ent {
		uint64_t	no;		/* turn_no: from 1, no gaps */
		uint64_t	acct;		/* turn_acct() */
		uint32_t	slot, seq;	/* the queue, its submission */
	}			turn_log[256];
#define RDNA2_TURN_LOG		256
	struct rdna2_hq		*clean_q;	/* the cleaner's, kept (task) */
	/*
	 * A clean that failed with the last owner's queues all stopped
	 * cleanly is the driver's fault, not the new owner's. clean_owed:
	 * the cores are not known clean; only a clean that lands clears it
	 * (a reset wipes neither LDS nor the register files), and every
	 * handover runs the cleaner anyway. clean_reset: the failed clean's
	 * reset is not done yet, so no handover (EIO); recover_driver keeps
	 * that reset off the give-up count. clean_fault_at: the last
	 * RDNA2_CLEAN_FAULTS_MAX faults; that many within
	 * RDNA2_CLEAN_WINDOW_S refuses handovers (EIO) until the oldest is
	 * older; a clean that lands clears them. hq_mtx.
	 */
	u_int			clean_faults;	/* since attach, for the log */
	sbintime_t		clean_fault_at[3];
	bool			clean_owed;
	u_int			clean_refused_gen; /* gpu_resets + 1 when last said */
	bool			clean_reset;
	bool			recover_driver;
	u_int			clean_ms_max;	/* the slowest clean that landed */
	/* The same in µs, and the last one: clean_ms_max's whole ms hide it. */
	u_int			clean_us_max, clean_us_last;
	/*
	 * rdna2_hq_wait sleeps that ended by their timeout, not the fence's
	 * interrupt (a clean whose wait counts these was paced by the
	 * timeout), and those of the last clean.
	 */
	u_int			hq_wait_timeouts, clean_wait_timeouts;
	u_int			dummy_dirty;	/* handovers that found it non-zero */
	uint64_t		canary_mc[2];	/* the aperture probe's pages */
	uint64_t		ap_lo, ap_hi;	/* its read-back, at the last write */
	u_int			clean_hangs;	/* inject 0x800: hung so far */
	uint32_t		excl_kind;
	uint64_t		excl_owner;
	u_int			excl_n;
	bool			gq_making;
	struct rdna2_hq		*gq_ring;
	bool			wptr_poll_on;	/* CP_PQ_WPTR_POLL_CNTL.EN */
	u_int			wptr_poll_offs;	/* turned off while idle */
	/*
	 * Each HQD slot's ring, EOP, MQD and writeback pages, made and mapped
	 * in the slot's GART window on its first use and kept until detach,
	 * so the window never points at freed memory (rdna2_hq.c).
	 */
	void			*hq_page[RDNA2_HQ_ALL][4];
	/* Stage 5c: the client node (rdna2_fe.c, fe/). */
	bool			fe_on;
	struct cdev		*fe_cdev;
	struct cdev		*fe_ctl_cdev;	/* atrium-gpuNctl */
	void			*fe_state;	/* the Rust front-end's */
	volatile u_int		fe_objs[RDNA2_FE_NKINDS]; /* open, by kind */
	volatile uint32_t	fe_fault_vmids;
	struct taskqueue	*fe_tq;
	struct task		fe_task;
	struct callout		fe_callout;
	struct sx		vm_sx;		/* VM tables (rdna2_vm.c) */
	/*
	 * Recovery (rdna2_recover.c): every client entry point that touches
	 * the GPU holds reset_sx shared; a GPU reset under open clients holds
	 * it exclusive. gpu_dead: a recovery failed, everything is refused.
	 */
	struct sx		reset_sx;
	bool			recovering;
	bool			gpu_dead;
	volatile u_int		recover_req;	/* sysctl recover=1 */
	u_int			gpu_resets;
	u_int			dead_check;	/* RDNA2_DEADCK_*, at attach */
	/*
	 * GL2 write-back and invalidate for freed client pages (rdna2_fe.c
	 * fe_gl2_sync): flushes are numbered as they start (gl2_started) and
	 * gl2_done is the last to finish; one runs at a time (gl2_busy).
	 * A thread in a free batch (gl2_batch_td) queues its BOs on
	 * gl2_batch and frees them after one flush. BOs whose flush could
	 * not run (a reset in progress, or a flush timed out, which asks for
	 * one) wait on gl2_parked, freed by the next good flush (fe_task) or
	 * successful recovery, or once the device is dead with bus mastering
	 * off. gpu_resets_ok counts recoveries that succeeded, each ending
	 * with its own GL2 flush.
	 */
	struct mtx		gl2_mtx;
	struct sx		kiq_sx;		/* making the KIQ */
	struct sx		gds_sx;		/* gds_job's page; after reset_sx */
	u_int			gl2_started;
	u_int			gl2_done;
	bool			gl2_busy;
	struct thread		*gl2_batch_td;
	void			*gl2_batch;
	void			*gl2_parked;
	u_long			gl2_parked_pages;
	u_int			gpu_resets_ok;
	/*
	 * GFXOFF (rdna2_gfxoff.c, kenv hw.atrium_rdna2.gfxoff=1). While
	 * gfx_holds is 0 the SMU may power GFX down; every path that touches
	 * a GC register holds it (rdna2_gfx_get), which disallows GFXOFF.
	 */
	bool			gfxoff_on;
	bool			gfx_lost;	/* no answer after a wake: no GC again */
	u_int			pings, ping_max_us;	/* wakes the KIQ answered */
	u_int			hq_maps, hq_map_us;	/* by the KIQ; slowest */
	u_int			hq_unmaps, hq_unmap_us;
	bool			kiq_res;	/* the KIQ took SET_RESOURCES */
	bool			kiq_mute;	/* TURN_TEST_KIQ: its doorbell skipped */
	int			gfxoff_cg;	/* clock gating with it */
	int			gfxoff_test;	/* RDNA2_GT_*, trial only */
	bool			ibprobe_base;	/* a landed job's state was said */
	int			ga_act, ga_at, ga_delay[2];	/* trial */
	u_int			ga_n, ga_us[2];
	int			ga_hyst;	/* RLC_PG_DELAY_3, 0: the default */
	sbintime_t		gq_read_t;	/* the CP had read a preamble */
	/* Trial: every fresh HQD's first submission comes first_us after it was ready. */
	int			first_us;	/* kenv and sysctl; 0: as it comes */
	u_int			first_n, first_late, first_min, first_max;
	u_int			pg_ons, pg_offs;	/* RDNA2_GT_PG_HOLD */
	/*
	 * The SMU may have GFX powered down: true from attach until it has
	 * answered DisallowGfxOff, and from just before AllowGfxOff is sent
	 * until the next such answer. A GC register access meanwhile can hang
	 * the machine (the SMU and fabric are the host CPU's too), so gc_r,
	 * gc_w and the GFX hub's refuse it (rdna2_gfx_rreg). gfx_sx once
	 * GFXOFF is on.
	 */
	volatile bool		gfx_off;
	volatile u_int		gfx_refused;	/* accesses refused */
	u_int			gfx_holds;	/* gfx_sx */
	struct sx		gfx_sx;
	struct timeout_task	gfx_allow_task;
	u_int			gfxoff_allows, gfxoff_wakes;
	u_int			gfxoff_allow_skips;	/* a reset was owed */
	int			gfxoff_want;	/* kenv gfxoff, at attach */
	int			gq_first;	/* kenv gq_first, default 1 */
#define RDNA2_GQ_FIRST_LOST	2	/* the first such IB is lost, once */
	u_int			pg_pauses;	/* for a graphics queue's start */
	u_int			gq_firsts;	/* first IBs that landed */
	sbintime_t		reset_at[3];	/* the last three, for the limit */
	/*
	 * Who the owed reset is charged to (hq_mark_bad, hq_mtx): every
	 * minted client whose queue stuck (its jail and its app's uid), or
	 * anon when a kernel or client-node queue is involved. A charged
	 * reset does not count toward giving up; its jails and uids are
	 * banned for RDNA2_BAN_S instead (new queues, mints and submissions),
	 * and past RDNA2_CHARGED_MAX charged resets a minute all minted work
	 * waits (rdna2_recover.c). One record per queue that can stick: 32
	 * compute slots and the graphics queue.
	 */
	struct { int32_t jail; uint32_t uid; bool ran; } culprit[RDNA2_HQ_PIPES * RDNA2_HQ_QUEUES + 1];
	u_int			nculprits;
	bool			culprits_more;	/* defence: one did not fit; pause */
	/*
	 * The copy engine wedged (sdma_wedged) on a minted copy queue's work,
	 * which is then among the culprits: the GFX reset it needs may be
	 * charged. sdma_anon: it wedged on the client node's.
	 */
	bool			sdma_charged, sdma_anon;
	bool			recover_anon;
	struct { int64_t who; sbintime_t at; } banned[128];	/* hq_mtx */
	sbintime_t		charged_at[4];	/* RDNA2_CHARGED_MAX */
	/*
	 * Hung queues killed, by account (rdna2_kill_note): the last
	 * RDNA2_KILL_FREE events, newest first, 0 none. hq_mtx.
	 */
	struct { int64_t who; sbintime_t at[RDNA2_KILL_FREE]; } kills[64];
	u_int			hang_kills;	/* counted in all */
	u_int			fault_left;	/* its own fault latched after a gfx reset */
	u_int			fault_other;	/* another VMID's, left to fe_task */
	u_int			kill_charges;	/* charged: past the free ones */
	u_int			reset_charges;	/* accounts charged a GPU reset */
	u_int			spared_jobs;	/* failed ECANCELED: another's reset */
	uint32_t		charge_uid;	/* the last of either's uid */
	u_int			gq_close;	/* RDNA2_GQCLOSE_* */
	sbintime_t		mint_paused_at;	/* 0: not paused */
	/* Stage 5: VMIDs in use (bit 0 is the kernel's), page-table pool. */
	uint32_t		vmids_used;
	u_int			vmid_root[16];	/* each VMID's PDB2 pool page */
	uint64_t		vmid_last[16];	/* each VMID's last page number */
	bitstr_t		*pt_used;
	u_int			pt_live;
	/* MSI for IH ring 0 (stage 4), if the platform gives one. */
	struct resource		*irq;
	int			irq_rid;
	void			*irq_cookie;
	bool			msi;
	volatile u_int		ih_irqs;
	bool			busmaster;
	/* The stage 3 CP check (rdna2_cp.c). */
	void			*cp_page[6];	/* ring, data, EOP, MQD, code, out */
	bool			cp_on;
	bool			gfx_offer;	/* graphics queues for clients */
	/*
	 * Failure containment (what the RDNA4 driver learned on the R9700):
	 * one TLB invalidation at a time; a hub that stopped acking fails
	 * every later flush at once instead of 100 ms each; an HQD that will
	 * not go inactive is never programmed again before a reset; fault
	 * lines are rate-limited so a storm cannot flood the console.
	 */
	struct mtx		inv_mtx;	/* the GART invalidation engine */
	struct sx		smu_sx;		/* one SMU conversation at a time */
	/* Copy queues (rdna2_sdma.c, rdna2_fe.c). */
	struct mtx		sdma_mtx;	/* the SDMA0 ring */
	bool			sdma_wedged;	/* halted: copy work fails */
	u_int			sdma_resets;	/* engine resets after a hang */
	u_int			copy_charges;	/* of those, charged to an app */
	uint32_t		copy_charge_uid; /* the last one's uid */
	u_int			copy_uncharged;	/* resets at a close, uncharged */
	struct rdna2_cq_track	*cq_live[16];	/* by window slot, sdma_mtx */
	bool			copy_on;	/* copy queues offered */
	uint32_t		cq_slots;	/* kernel IB windows in use */
	uint32_t		sdma_seen;	/* fence at the last trap seen */
	bool			hub_wedged;	/* a flush timed out: EIO after */
	uint32_t		hq_bad;		/* fe slots whose HQD is stuck */
	u_int			slot_check;	/* 0 passed, else the slot */
#define RDNA2_SLOT_CHECK_NONE	255		/* not run, or no table entry */
	struct timeval		ih_fault_last;
	int			ih_fault_pps;
	u_int			ih_fault_quiet;	/* fault lines not printed */
	u_int			ih_overflows;
	/* kenv hw.atrium_rdna2.inject: RDNA2_INJECT_* (positive controls). */
	u_int			inject;
	/* The cleaner (rdna2_clean.c): its code pages, and the runs that landed. */
	void			*clean_page[3];
	u_int			cleans;
	/*
	 * Kernel-enforced GPU broker & compositor leases (docs/spec/gpu-brokerd.md
	 * §2.3, §4.1): host-only sysctls dev.atrium_gpu_amd_rdna2.N.{broker_lease,
	 * compositor_lease} ("<jail>:<uid>" or ""). Guarded by hq_mtx.
	 */
	int			broker_lease_set;
	uid_t			broker_lease_uid;
	char			broker_lease_jail[MAXHOSTNAMELEN];
	int			compositor_lease_set;
	uid_t			compositor_lease_uid;
	char			compositor_lease_jail[MAXHOSTNAMELEN];
	/* cdevpriv-scoped responsiveness lease state (hq_mtx). */
	uint64_t		resp_lease_id;
	sbintime_t		resp_lease_until;
};

/*
 * kenv hw.atrium_rdna2.inject bits. Every bit is reserved here, on main,
 * before any branch uses it, so two branches never take the same one:
 *   0x1 .. 0x4000     defined below (main)
 *   0x8000            NO_FAULT_DEFAULT  (rdna2-dummy-page only, a diagnostic; reserved)
 *   0x10000           COPY_UNCHECKED    (rdna2-copy-bound)
 *   0x20000           SETTLE_SHORT      (rdna2-copy-bound)
 *   0x40000           SETTLE_NOHEAD     (rdna2-copy-bound)
 *   0x80000           DUMMY_PLANT       (rdna2-dummy-page)
 *   0x100000          DEAD_WIDEN        (rdna2-dead-range)
 *   0x200000          DEAD_NONE         (rdna2-dead-range)
 *   0x400000          DEAD_RACE         (rdna2-dead-range)
 *   0x800000          DEAD_LATE         (rdna2-dead-range)
 *   0x1000000 and up  free: take the next one here first
 */
#define RDNA2_INJECT_HUB_WEDGE	0x1	/* the first client flush times out */
#define RDNA2_INJECT_HQD_STUCK	0x2	/* the first queue stop fails */
#define RDNA2_INJECT_FAULT_QUIET 0x4	/* no fault lines, only the count */
#define RDNA2_INJECT_NO_KILL	0x8	/* queue resets leave the waves */
/* A copy submission whose first op is a fill of RDNA2_INJECT_SDMA_MARK
 * waits on memory that never changes first: the copy engine hangs. */
#define RDNA2_INJECT_SDMA_HANG	0x10
#define RDNA2_INJECT_SDMA_MARK	0x4a4e4721u
#define RDNA2_INJECT_NO_DOORBELL 0x20	/* submits skip the doorbell */
/*
 * No cache upkeep for clients: no kernel ACQUIRE_MEM before client IBs, no
 * GL2 flush before freed pages go back. The negative control for
 * si_cache; FEAT_CACHE_ISOLATED is not reported while it is set.
 */
#define RDNA2_INJECT_NO_CACHE	0x40
/*
 * Every client page mapped MTYPE UC instead of NC, so GL2 does not keep
 * them: a diagnostic, to tell a stale GL2 line from other faults.
 */
#define RDNA2_INJECT_VM_UC	0x80
/* The cleaner is skipped at a handover: the control for si_leftover. */
#define RDNA2_INJECT_NO_CLEAN	0x100
/* The next client compute queue fails to be made, after its hold is taken. */
#define RDNA2_INJECT_QNEW_FAIL	0x200
/* The cleaner's IB is padded past its 128 dwords: the clean fails, EIO. */
#define RDNA2_INJECT_CLEAN_OVER	0x400
/* The cleaner waits for a wave that never comes: its fence times out. */
#define RDNA2_INJECT_CLEAN_HANG	0x800
/* A diagnostic only: the cleaner on the new graphics queue's own ring. No
 * wave of a VMID 0 dispatch starts there (run igpu-20261226T162710Z-
 * gfxleft: "0 of 16"); find out why before moving the cleaner back. */
#define RDNA2_INJECT_CLEAN_ON_GQ 0x1000
/* The clients' GDS, GWS and OA ranges keep what the reset gave them, and
 * sysctl gds_open works (EPERM without this bit): the control for
 * si_leftover gds. */
#define RDNA2_INJECT_GDS_OPEN	0x2000
/* The cleaner's pages are mapped the old way: at the first clean, with no
 * GART flush after (the negative control for rdna2_clean_prepare). */
#define RDNA2_INJECT_CLEAN_LATE	0x4000
/* (0x8000: rdna2-dummy-page's.) Copy requests are not checked against the
 * VM's bindings (fe/vm.rs copy_claim): a client's copy can fault again, so
 * si_client_test checks the fault stays inside its VM. */
#define RDNA2_INJECT_COPY_UNCHECKED 0x10000
/* A settle wait's cap is 10 ms, not RDNA2_FE_SETTLE_MS, and the ring head
 * counts as stuck at once (RDNA2_FE_HEAD_MS 0): si_client_test 9e and 9g
 * reach the cap behind copy work that is still moving, and it is charged
 * to the head's owner. */
#define RDNA2_INJECT_SETTLE_SHORT 0x20000
/* As SETTLE_SHORT, but the head never counts as stuck: si_client_test 9f,
 * the cap reached while the head keeps changing (reset uncharged). */
#define RDNA2_INJECT_SETTLE_NOHEAD 0x40000
/* sysctl dummy_plant works (EPERM without this bit, set at attach): the
 * handover check's positive control. */
#define RDNA2_INJECT_DUMMY_PLANT 0x80000
/*
 * The hq self-test's negative controls, each one old way of dead ranges:
 * DEAD_WIDEN keeps one range and widens it over what landed between two
 * resets; DEAD_NONE records none for a compute queue reset.
 */
#define RDNA2_INJECT_DEAD_WIDEN	0x100000
#define RDNA2_INJECT_DEAD_NONE	0x200000
/*
 * A queue reset (and a stop that has to kill waves, rdna2_hq_stop) meets
 * the race its dead range is for: between its fence
 * read and the wave kill, the CPU writes the fence forward to the hung
 * work's number, as the CP can when the kill lets it run on. The hung work
 * must still read failed. With DEAD_LATE too, the reset takes the fence
 * from after the kill (the old order), and the hung work reads DONE.
 */
#define RDNA2_INJECT_DEAD_RACE	0x400000
#define RDNA2_INJECT_DEAD_LATE	0x800000
/*
 * A minted client's graphics queue closed with a hung job, once each: the
 * ring counts as stuck after the wave kill, or its preempt as failed (not
 * sent, so the queue is still mapped). Either way a GPU
 * reset is owed by that client (si_leftover stuckclose).
 */
#define RDNA2_INJECT_CLOSE_STUCK 0x1000000
#define RDNA2_INJECT_CLOSE_PREEMPT 0x2000000
/* Nobody is charged for a stuck or a killed queue: the
 * negative control for si_leftover stuckclose and killcharge. */
#define RDNA2_INJECT_NO_CHARGE	0x4000000
/* 0x10000000 and 0x20000000: branches rdna2-resetq-probe, rdna2-kill-teardown. */
/* The attach's slot check fails at its last slot: no client node. */
#define RDNA2_INJECT_SLOT_FAIL	0x8000000
/* A wave kill marks no work of the VM's other queues (the old way: it reads
 * done): the control for si_leftover killsib. */
#define RDNA2_INJECT_NO_SIBLINGS 0x40000000
/* A wake's ping is queued but its doorbell not rung: it is lost (gfx_ping). */
#define RDNA2_INJECT_PING_LOST	0x80000000u
/*
 * sysctl gq_close: how the last close of a graphics queue that had to kill
 * waves went (rdna2_hq_stop). 0: none yet.
 */
#define RDNA2_GQCLOSE_KILLED	0x01
#define RDNA2_GQCLOSE_STUCK	0x02	/* the ring did not reach its end */
#define RDNA2_GQCLOSE_PREEMPT	0x04	/* the preempt failed */
#define RDNA2_GQCLOSE_OWED	0x20	/* a GPU reset is owed */
/*
 * sysctl hq_dead_check: what the hq self-test read (rdna2_hq_test), for
 * si_leftover deadcheck. 0x1f with RAN: as it must be.
 */
#define RDNA2_DEADCK_HANG1	0x01	/* the first hang reads failed */
#define RDNA2_DEADCK_BETWEEN	0x02	/* landed work between reads done */
#define RDNA2_DEADCK_HANG2	0x04	/* the second hang reads failed */
#define RDNA2_DEADCK_STOP_DONE	0x08	/* landed before a stop: done */
#define RDNA2_DEADCK_STOP_HANG	0x10	/* the stop's hang: not done */
#define RDNA2_DEADCK_RAN	0x100	/* the test got to its end */
/* Failed cleans (driver faults) in a window after which none is tried. */
#define RDNA2_CLEAN_FAULTS_MAX	3
#define RDNA2_CLEAN_WINDOW_S	60
/* The cleaner's first N cleans after attach hang (RDNA2_INJECT_CLEAN_HANG). */
#define RDNA2_CLEAN_HANGS	3
/* Parked pages (gl2_parked) past which new BOs are refused: 256 MiB. */
#define RDNA2_GL2_PARKED_MAX	65536ul

/* SMU 13.0.5 mailbox (MP1 segment 0, dwords; past BAR5, so indirect). */
#define MP1_1305_C2PMSG_2	(0xbee142 + 0xb00000 / 4)	/* message */
#define MP1_1305_C2PMSG_33	(0xbee261 + 0xb00000 / 4)	/* response */
#define MP1_1305_C2PMSG_34	(0xbee262 + 0xb00000 / 4)	/* argument */
/* GC 10.3 registers this module reads (dwords). */
#define GC103_RLC_CNTL		0x4c00	/* segment 1 */
#define GC103_CP_STAT		0x0f40	/* segment 0 */
#define GC103_RLC_BOOTLOAD_STATUS 0x4e8d /* segment 1; bit 31 complete */

bool	rdna2_reg(const struct rdna2_ip_ver *v, u_int seg, uint32_t reg,
	    uint64_t *byte);				/* rdna2_pci.c */
bool	rdna2_read_any(struct rdna2_softc *sc, uint64_t byte, uint32_t *v);
bool	rdna2_write_any(struct rdna2_softc *sc, uint64_t byte, uint32_t v);
int	rdna2_smu_msg(struct rdna2_softc *sc, uint32_t msg, uint32_t arg,
	    uint32_t *resp);				/* rdna2_smu.c */
bool	rdna2_rlc_running(struct rdna2_softc *sc);
int	rdna2_smu_metrics(struct rdna2_softc *sc, const char *label);
int	rdna2_smu_msg_out(struct rdna2_softc *sc, uint32_t msg, uint32_t arg,
	    uint32_t *resp, uint32_t *out);
/* GFXOFF (rdna2_gfxoff.c). */
int	rdna2_gfxoff_start(struct rdna2_softc *sc);
void	rdna2_gfxoff_stop(struct rdna2_softc *sc);
void	rdna2_gfxoff_rlc(struct rdna2_softc *sc, bool on);
#define RDNA2_GT_NO_PG		0x1	/* RLC power gating stays off */
#define RDNA2_GT_NO_ALLOW	0x2	/* AllowGfxOff is never sent */
#define RDNA2_GT_OLD_ORDER	0x4	/* after a reset gating first */
#define RDNA2_GT_PROBE		0x8	/* a graphics ring not read is probed */
#define RDNA2_GT_SAFE		0x10	/* a graphics queue changes in RLC safe mode */
#define RDNA2_GT_PG_HOLD	0x100	/* RLC power gating only while nobody holds GFX */
#define RDNA2_GT_RING_ANEW	0x400	/* the shared ring is made anew once unused */
#define RDNA2_GT_GAP		0x200	/* say when a graphics queue's first job came */
#define RDNA2_GT_OFF_UNMAPPED	0x20	/* no gating while none is mapped */
/* gfxoff_act: what is done before a graphics map (gfxoff_at 1) and before a
 * graphics queue's first job (gfxoff_at 2), to split the cure of kit next62. */
#define RDNA2_GA_WRITE		0x1	/* the hub contexts written again */
#define RDNA2_GA_FLUSH		0x2	/* the TLBs flushed, as rdna2_vm_flush does */
#define RDNA2_GA_L2		0x4	/* the GFX hub's L2 only */
#define RDNA2_GA_DELAY		0x8	/* only gfxoff_act_d1 or d2 us of waiting */
#define RDNA2_GA_READ		0x10	/* the contexts read, nothing written */
#define RDNA2_GA_OTHERS		0x20	/* before the job: every VMID but its own */
#define RDNA2_GA_RING		0x40	/* base and flush from the ring, every job */
void	rdna2_ga_act(struct rdna2_softc *sc, u_int own);
u_int	rdna2_ga_ring(struct rdna2_softc *sc, u_int vmid, uint32_t *p);
#define RDNA2_GA_RING_DW	19
uint64_t rdna2_vm_pd(struct rdna2_softc *sc, u_int v);
#define RDNA2_GT_STEPS		4
void	rdna2_gating_locked(struct rdna2_softc *sc, bool on);
void	rdna2_hub_ctx_say(struct rdna2_softc *sc, u_int vmid, const char *when);
void	rdna2_vm_again(struct rdna2_softc *sc, u_int v);
void	rdna2_gq_ib_probe(struct rdna2_softc *sc, struct rdna2_hq *q);
const char *rdna2_gating_step(struct rdna2_softc *sc, u_int step);
int	rdna2_gfxoff_forbid(struct rdna2_softc *sc, const char *when);
bool	rdna2_reset_owed(struct rdna2_softc *sc);
bool	rdna2_psp_ring_gone(struct rdna2_softc *sc);
int	rdna2_pg_off(struct rdna2_softc *sc, const char *when);
uint32_t	rdna2_pg_cntl(struct rdna2_softc *sc);
int	rdna2_pg_pause(struct rdna2_softc *sc, bool *paused);	/* hq_mtx */
void	rdna2_pg_resume(struct rdna2_softc *sc);	/* hq_mtx */
void	rdna2_gfx_refused_say(struct rdna2_softc *sc, bus_size_t off, bool wr);
uint32_t	rdna2_smuio_gfx_misc(struct rdna2_softc *sc);
void	rdna2_gfx_get(struct rdna2_softc *sc);
void	rdna2_gfx_put(struct rdna2_softc *sc);
bool	rdna2_gfx_is_held(struct rdna2_softc *sc);
int	rdna2_gfx_reset(struct rdna2_softc *sc, const char *why);
void	rdna2_hdp_flush(struct rdna2_softc *sc);	/* rdna2_psp.c */
int	rdna2_gmc_start(struct rdna2_softc *sc);	/* rdna2_gmc.c */
void	rdna2_gmc_stop(struct rdna2_softc *sc);
int	rdna2_gfxhub_restore(struct rdna2_softc *sc);
int	rdna2_gart_map(struct rdna2_softc *sc, uint64_t gart, vm_paddr_t pa);
int	rdna2_gart_flush(struct rdna2_softc *sc);
uint32_t rdna2_gfxhub_fault(struct rdna2_softc *sc, uint64_t *page);
#define	GFXHUB_FAULT_VMID(st)	(((st) >> 20) & 0xf)
void	rdna2_gmc_report(struct rdna2_softc *sc, const char *when);
uint64_t rdna2_hub_ctx_end(struct rdna2_softc *sc, bool gc, u_int vmid);
int	rdna2_gmc_canary(struct rdna2_softc *sc, uint32_t v, uint64_t *mc);
void	rdna2_gmc_aperture(struct rdna2_softc *sc, uint64_t *lo,
	    uint64_t *hi);
int	rdna2_ih_drain(struct rdna2_softc *sc, const char *when);
int	rdna2_cp_test(struct rdna2_softc *sc, int level);
void	rdna2_cp_vmid_init(struct rdna2_softc *sc, u_int vmid);
/* What each VMID may reach, as read back: sysctl vmid_regs, 16 of these. */
struct rdna2_vmid_regs {
	uint32_t	gds_base, gds_size, gws, oa;
	uint32_t	sh_mem_config, sh_mem_bases;
	uint32_t	tba[2], tma[2];
};
int	rdna2_gds_close(struct rdna2_softc *sc);
void	rdna2_gds_open(struct rdna2_softc *sc, u_int vmids);
void	rdna2_vmid_regs(struct rdna2_softc *sc, struct rdna2_vmid_regs *r);

/*
 * Who each submission on the shared graphics ring belongs to, by fence
 * number (seq % RDNA2_HQ_OWN): the ring runs them in order, so the owner
 * of the oldest that did not land is whom its hang is charged to.
 */
#define RDNA2_HQ_OWN		128
struct rdna2_hq_own {
	uint32_t	seq;
	int32_t		blame;
	uint32_t	uid;
	bool		sw;	/* the switch sequence, after that owner's */
};

/* Submissions lo to hi, both included. */
struct rdna2_hq_range {
	uint32_t	lo, hi;
};

/*
 * Dead ranges a hardware queue keeps: one per reset that dropped work, so
 * work that landed between two resets is not marked failed. When they run
 * out the two oldest merge, widening (failed, never done).
 */
#define RDNA2_HQ_DEAD_N	4

/* A kernel compute queue on MEC1 (rdna2_hq.c). */
struct rdna2_hq {
	u_int		pipe, queue, slot;
	u_int		db;		/* doorbell, dwords into BAR2 */
	void		*page[4];	/* ring, EOP, MQD, writeback */
	uint32_t	wptr;		/* dwords written, wraps */
	uint32_t	seq;		/* last fence issued */
	bool		fresh;		/* trial: nothing submitted since ready_t */
	sbintime_t	ready_t;	/* trial: programmed, or gating on since */
	u_int		vmid;		/* the VM its client IBs run in */
	u_int		resets;
	int32_t		blame;		/* jail a reset it causes is charged to; 0 none */
	uint32_t	blame_uid;	/* and that app's own uid; RDNA2_NO_UID none */
	/*
	 * sc->gpu_resets + 1 when work was last submitted (fe_q_submit), 0
	 * never: a queue that has run nothing since the last GPU reset can't
	 * have hung the CP. The driver's own record, not ring or fence state
	 * the client can write.
	 */
	u_int		ran_gen;
	/* The shared graphics ring's (sc->gq_ring): its submissions' owners. */
	struct rdna2_hq_own *own;
	bool		live;
	bool		gfx;		/* ME pipe 0 queue 0, mapped by the KIQ */
	/*
	 * A client's virtual graphics queue (turns or gq_share): the kernel ring
	 * its work runs on, else NULL. Its fence page, numbers and dead ranges
	 * are its own, as a hardware queue's are; it has no ring page or HQD.
	 */
	struct rdna2_hq	*ring;
	uint32_t	owner_kind;	/* rdna2_fe_q_new's; held: counted in excl_n */
	uint64_t	owner;
	bool		held;
	/*
	 * With turns: jobs not written yet, oldest first. They have the
	 * numbers after seq. stopping: takes no more. overrun: others waited
	 * past the limit behind its work. hung: the hang check found it with
	 * others waiting. served: turn_no at its account's last turn. hq_mtx.
	 */
	struct rdna2_wait wait[RDNA2_WAIT_N];
	u_int		wait_head, nwait;
	bool		stopping, overrun, hung;
	uint64_t	served;
	bool		kiq;
	/*
	 * Submissions a reset dropped, oldest first: each [lo, hi] reads as
	 * failed, never done, whatever the fence says. hq_mtx.
	 */
	u_int		ndead;
	struct rdna2_hq_range dead[RDNA2_HQ_DEAD_N];
	/*
	 * Of those, the ones a GPU reset dropped that this queue's account did
	 * not owe: they read SPARED, not DEAD (rdna2_fe.h). Past
	 * RDNA2_HQ_DEAD_N ranges the oldest is forgotten and reads DEAD, never
	 * the reverse. owes: the next GPU reset is this account's doing.
	 * hq_mtx.
	 */
	u_int		nspared;
	struct rdna2_hq_range spared[RDNA2_HQ_DEAD_N];
	bool		owes;
	/*
	 * Submissions not finished when another queue's stop or reset killed
	 * the waves of their VMID: their fences still land, and then they read
	 * failed, never done. Not before: until its fence lands the GPU may
	 * still run one, and its memory must stay. One range a kill, given up once older than the job asked about; past
	 * RDNA2_HQ_DEAD_N of them the two oldest merge, which can only fail
	 * this queue's landed work the front end has not retired. hq_mtx.
	 */
	u_int		nkilled;
	struct rdna2_hq_range killed[RDNA2_HQ_DEAD_N];
	/*
	 * A reset of this queue failed, so a GPU reset is owed: (lost_lo,
	 * lost_hi] was dropped, whatever the fence says by then. Kept apart
	 * from dead[], which hq_mark_bad skips when it looks for whom to
	 * charge; rdna2_hq_restore makes it a dead range. hq_mtx.
	 */
	bool		lost;
	uint32_t	lost_lo, lost_hi;
	/*
	 * The last rdna2_hq_reset's fence, read before the waves were killed
	 * and again after (as the old code read it), for the self-test.
	 */
	uint32_t	rst_fence_pre, rst_fence_post;
	uint32_t	eop_was[2];	/* EOP_RPTR, _WPTR found when programmed */
	uint32_t	eop_made;	/* EOP_RPTR read back once active */
	/*
	 * Stopped: the last fence that landed by itself. The queue's state is
	 * read from here and its own dead range, not from the hardware queue:
	 * a wave kill at the stop can push the fence past work that never
	 * finished. hq_mtx.
	 */
	bool		ended;
	uint32_t	end_fence;
};
uint32_t rdna2_hq_landed(const struct rdna2_hq *q);
void	rdna2_hq_end(struct rdna2_hq *q, uint32_t fence);
int	rdna2_vq_page(struct rdna2_softc *sc, struct rdna2_hq *q, u_int slot);
void	rdna2_mec_enable(struct rdna2_softc *sc);
void	rdna2_hq_dead_add(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint32_t lo, uint32_t hi);
void	rdna2_mec_disable(struct rdna2_softc *sc);
void	rdna2_wptr_poll(struct rdna2_softc *sc, bool on);
void	rdna2_hq_idle(struct rdna2_softc *sc);
int	rdna2_hq_create(struct rdna2_softc *sc, struct rdna2_hq *q, u_int pipe,
	    u_int queue);
int	rdna2_hq_create_gfx(struct rdna2_softc *sc, struct rdna2_hq *q);
void	rdna2_hq_kiq_stop(struct rdna2_softc *sc);
int	rdna2_gl2_flush_once(struct rdna2_softc *sc, bool in_recovery);
int	rdna2_hq_kiq_ensure(struct rdna2_softc *sc);
int	rdna2_kiq_ping(struct rdna2_softc *sc, u_int ms, u_int *us);
void	rdna2_fe_gl2_unpark(struct rdna2_softc *sc, bool flushed);
void	rdna2_pkt_acquire_all(uint32_t *p);
int	rdna2_hq_submit(struct rdna2_softc *sc, struct rdna2_hq *q,
	    const uint32_t *dw, u_int n, uint32_t *seq);
bool	rdna2_hq_done(struct rdna2_hq *q, uint32_t seq);
int	rdna2_hq_wait(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq,
	    u_int ms);
int	rdna2_hq_reset(struct rdna2_softc *sc, struct rdna2_hq *q);
void	rdna2_hq_stop(struct rdna2_softc *sc, struct rdna2_hq *q);
void	rdna2_hq_free(struct rdna2_hq *q);
void	rdna2_hq_kill_vmid(struct rdna2_softc *sc, u_int vmid);
bool	rdna2_hq_killed(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint32_t seq);
int	rdna2_clean_run(struct rdna2_softc *sc, struct rdna2_hq *q);
int	rdna2_clean_handover(struct rdna2_softc *sc);
void	rdna2_gds_zero(struct rdna2_softc *sc, const char *when);
int	rdna2_gds_retry(struct rdna2_softc *sc);
int	rdna2_gds_word(struct rdna2_softc *sc, uint32_t *v, bool set);
/*
 * With turns on two MEC slots are set aside: the cleaner's (pipe 3 queue 3),
 * and one only the client node, the compositor's, may take (pipe 2 queue 3),
 * so that apps can't use up every slot before it.
 */
#define RDNA2_CLEAN_SLOT	(RDNA2_HQ_PIPES * RDNA2_HQ_QUEUES - 1)
#define RDNA2_NODE_SLOT		(RDNA2_CLEAN_SLOT - 1)
int	rdna2_clean_turn(struct rdna2_softc *sc);
void	rdna2_clean_turn_free(struct rdna2_softc *sc);
/* kenv hw.atrium_rdna2.turns_test: the negative controls. */
#define RDNA2_TURN_TEST_OVERLAP	0x1	/* written with others' work on */
#define RDNA2_TURN_TEST_CLOCK	0x2	/* the hang clock runs while it waits */
#define RDNA2_TURN_TEST_MARK	0x4	/* a kill marks jobs that wait, too */
#define RDNA2_TURN_TEST_STUCK	0x8	/* one app's close that kills is stuck */
#define RDNA2_TURN_TEST_ORDER	0x10	/* the oldest job next, whoever's */
/* The switch sequence (rdna2_switch.c) without one of its parts. */
#define RDNA2_TURN_TEST_SW_CONTEXT 0x20
#define RDNA2_TURN_TEST_SW_REGS	0x40
#define RDNA2_TURN_TEST_SW_CP	0x80
#define RDNA2_TURN_TEST_CE	0x100	/* the constant engine's RAM is kept */
#define RDNA2_TURN_TEST_LATCH	0x200	/* a virtual queue's fault stays */
#define RDNA2_TURN_TEST_SW_HANG	0x400	/* one switch after an app's work hangs */
#define RDNA2_TURN_TEST_PERF	0x800	/* a handover leaves the counters on */
#define RDNA2_TURN_TEST_GDS_FAIL 0x1000	/* rdna2_gds_zero's job is not run */
#define RDNA2_TURN_TEST_GDS_ONCE 0x2000	/* the first time only */
#define RDNA2_TURN_TEST_CE_HALT	0x4000	/* the constant engine stays halted */
#define RDNA2_TURN_TEST_CE_IB	0x8000	/* clients' graphics IBs go to it */
#define RDNA2_TURN_TEST_KIQ	0x10000	/* one app's unmap: the KIQ is silent */
int	rdna2_ce_prepare(struct rdna2_softc *sc);
u_int	rdna2_ce_put(struct rdna2_softc *sc, uint32_t *p);
int	rdna2_switch_prepare(struct rdna2_softc *sc);
void	rdna2_switch_free(struct rdna2_softc *sc);
int	rdna2_switch_put(struct rdna2_softc *sc, const struct rdna2_hq *q);
uint32_t rdna2_me_cntl(struct rdna2_softc *sc);
u_int	rdna2_csb_copy(uint32_t *p, u_int cap);
void	rdna2_hq_fault_unlatch(struct rdna2_softc *sc, u_int vmid);
u_int	rdna2_turn_log(struct rdna2_softc *sc, struct rdna2_turn_ent *out);
void	rdna2_turn_check(struct rdna2_softc *sc);
void	rdna2_turn_run(struct rdna2_softc *sc);
int	rdna2_turn_submit(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint64_t va, uint32_t dw, u_int vmid, uint32_t *seq);
bool	rdna2_turn_state(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint32_t seq, int *state);
void	rdna2_turn_drop(struct rdna2_softc *sc, struct rdna2_hq *q, bool stop);
void	rdna2_turn_release(struct rdna2_softc *sc, const struct rdna2_hq *q);
bool	rdna2_turn_beside(struct rdna2_softc *sc, const struct rdna2_hq *q);
bool	rdna2_turn_charge_now(struct rdna2_softc *sc, const struct rdna2_hq *q,
	    bool beside);
int	rdna2_fe_q_put(struct rdna2_softc *sc, struct rdna2_hq *q, uint64_t va,
	    uint32_t dw, u_int vmid, uint32_t *seq);		/* hq_mtx */
int	rdna2_fe_handover(struct rdna2_softc *sc);
bool	rdna2_fe_clean_limited(struct rdna2_softc *sc);		/* hq_mtx */
bool	rdna2_hq_busy(const struct rdna2_hq *q);		/* hq_mtx */
bool	rdna2_hq_skip(struct rdna2_softc *sc, struct rdna2_hq *q, u_int n);
bool	rdna2_hq_slot_ok(const struct rdna2_softc *sc, u_int slot);
u_int	rdna2_hq_queues(const struct rdna2_softc *sc);
int	rdna2_hq_slots_check(struct rdna2_softc *sc);
int	rdna2_hq_submit_own(struct rdna2_softc *sc, struct rdna2_hq *q,
	    const uint32_t *dw, u_int n, uint32_t *seq,
	    struct rdna2_hq *vq);
int	rdna2_hq_submit_locked(struct rdna2_softc *sc, struct rdna2_hq *q,
	    const uint32_t *dw, u_int n, uint32_t *seq,
	    struct rdna2_hq *vq);
#define RDNA2_FENCE_NONE	0
#define RDNA2_FENCE_WAIT	1
#define RDNA2_FENCE_REFUSE	2
int	rdna2_hq_fence(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint64_t *va, uint32_t *seq);
void	rdna2_clean_free(struct rdna2_softc *sc);
int	rdna2_clean_prepare(struct rdna2_softc *sc);
#define RDNA2_NO_UID	0xffffffffu
/*
 * Was `at` (0: never) less than `s` seconds before `now`? Both sbinuptime():
 * 64 bits, seconds in the top 32, so it does not wrap in the 68 years an
 * uptime may last, as ticks does (2^31 at 1000 Hz is 25 days).
 */
#define RDNA2_RECENT(now, at, s) \
	((at) != 0 && (now) - (at) < (sbintime_t)(s) * SBT_1S)
/* Banned: the jail or the uid was charged in the last minute. hq_mtx. */
bool	rdna2_banned(struct rdna2_softc *sc, int32_t jail, uint32_t uid);
uint64_t rdna2_ban_until_ns(struct rdna2_softc *sc, int32_t jail, uint32_t uid);
bool	rdna2_mint_paused(struct rdna2_softc *sc);		/* hq_mtx */
/* q's waves were killed (a hang, or its close) and no GPU reset is owed for
 * it: counted, and past RDNA2_KILL_FREE a minute charged. hq_mtx. */
void	rdna2_kill_note(struct rdna2_softc *sc, const struct rdna2_hq *q,
	    bool beside);
/*
 * A copy queue's work hung the copy engine. Reset (wedged false): charged
 * now to the queue's jail and uid, if minted. Wedged: the GFX reset it
 * needs is the queue's to owe (charged if every other culprit is minted).
 */
void	rdna2_charge_copy(struct rdna2_softc *sc, int32_t jail, uint32_t uid,
	    bool wedged);
bool	rdna2_hq_dead(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq);
/* Of a dead one: dropped by a GPU reset another account (or no one) owed? */
bool	rdna2_hq_spared(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint32_t seq);
/* One account, as bans see it: the same jail or uid; jail 0 only by both. */
bool	rdna2_same_account(int32_t jail_a, uint32_t uid_a, int32_t jail_b,
	    uint32_t uid_b);
bool	rdna2_hq_dropped(struct rdna2_softc *sc, struct rdna2_hq *q,
	    uint32_t seq);
int	rdna2_hq_restore(struct rdna2_softc *sc);
void	rdna2_hq_pages_free(struct rdna2_softc *sc);
uint32_t rdna2_hq_rptr(struct rdna2_hq *q);
void	rdna2_hq_report(struct rdna2_softc *sc, struct rdna2_hq *q,
	    const char *why);
u_int	rdna2_pkt_ib(uint32_t *p, uint64_t va, u_int dw, u_int vmid);
int	rdna2_hq_test(struct rdna2_softc *sc);
void	rdna2_gmc_fault_clear(struct rdna2_softc *sc);
void	rdna2_gfxhub_fault_clear(struct rdna2_softc *sc);
int	rdna2_sdma_up(struct rdna2_softc *sc);
int	rdna2_sdma_submit_ib(struct rdna2_softc *sc, uint64_t va, u_int dw,
	    u_int vmid, bool hang, struct rdna2_cq_track *t, uint32_t *seq);
int	rdna2_sdma_reset(struct rdna2_softc *sc);
bool	rdna2_sdma_quiesce(struct rdna2_softc *sc);
void	rdna2_sdma_restore(struct rdna2_softc *sc, bool was_on);
int	rdna2_rlc_safe_mode(struct rdna2_softc *sc, bool on);	/* hq_mtx */
bool	rdna2_sdma_done(uint32_t seq);
uint32_t	rdna2_sdma_rptr(struct rdna2_softc *sc);
uint32_t	rdna2_sdma_next(void);
void	rdna2_sdma_trap(struct rdna2_softc *sc);
bool	rdna2_sdma_seen(struct rdna2_softc *sc, uint32_t seq);
void	rdna2_sdma_wedge(struct rdna2_softc *sc);
/* rdna2_gq.c: the graphics queue (stage 9b). */
int	rdna2_gq_test(struct rdna2_softc *sc, int level);
void	rdna2_gq_stop(struct rdna2_softc *sc);
void	rdna2_gq_free(struct rdna2_softc *sc);
int	rdna2_sdma_test(struct rdna2_softc *sc);		/* rdna2_sdma.c */
void	rdna2_sdma_stop(struct rdna2_softc *sc);
void	rdna2_sdma_free(struct rdna2_softc *sc);

/* A GPU address space (rdna2_vm.c). */
struct rdna2_vm {
	u_int		vmid;		/* 0: none */
	u_int		root;		/* pool page of the PDB2 */
	u_int		pages;		/* table pages it holds */
};
#define RDNA2_VM_X	(1ull << 4)
#define RDNA2_VM_R	(1ull << 5)
#define RDNA2_VM_W	(1ull << 6)
/*
 * Map the page MTYPE UC, not NC: for pages the kernel writes from the CPU
 * and the GPU reads with no invalidate between (copy queues' IB slots).
 */
#define RDNA2_VM_UC	(1ull << 62)
int	rdna2_vm_init(struct rdna2_softc *sc);
void	rdna2_vm_fini(struct rdna2_softc *sc);
int	rdna2_vm_create(struct rdna2_softc *sc, struct rdna2_vm *vm,
	    uint64_t end);
void	rdna2_vm_destroy(struct rdna2_softc *sc, struct rdna2_vm *vm);
int	rdna2_vm_map(struct rdna2_softc *sc, struct rdna2_vm *vm, uint64_t va,
	    vm_paddr_t pa, uint64_t prot);
int	rdna2_vm_unmap(struct rdna2_softc *sc, struct rdna2_vm *vm,
	    uint64_t va);
int	rdna2_vm_flush(struct rdna2_softc *sc, struct rdna2_vm *vm);
int	rdna2_vm_restore(struct rdna2_softc *sc);
void	rdna2_hub_ctx_set(struct rdna2_softc *sc, u_int vmid, uint64_t pd,
	    uint64_t last_pfn);
int	rdna2_hub_flush_vmid(struct rdna2_softc *sc, u_int vmid);		/* rdna2_cp.c */
void	rdna2_cp_stop(struct rdna2_softc *sc);
void	rdna2_cp_free(struct rdna2_softc *sc);
#define RDNA2_GART_SIZE		(512ull << 20)

int	rdna2_psp_start(struct rdna2_softc *sc, int level);	/* rdna2_psp.c */
void	rdna2_psp_stop(struct rdna2_softc *sc);
void	rdna2_psp_unload(struct rdna2_softc *sc);
int	rdna2_psp_reload(struct rdna2_softc *sc);
int	rdna2_recover(struct rdna2_softc *sc, const char *why);
bool	rdna2_recover_needed(struct rdna2_softc *sc, const char **why);

static inline uint32_t
rdna2_rreg(struct rdna2_softc *sc, bus_size_t off)
{
	return (bus_read_4(sc->regs, off));
}

static inline void
rdna2_wreg(struct rdna2_softc *sc, bus_size_t off, uint32_t v)
{
	bus_write_4(sc->regs, off, v);
}

/*
 * GC registers go through these: nothing reaches the bus while GFX may be
 * powered down. A refused read is all ones, as from a device that is gone.
 */
static inline uint32_t
rdna2_gfx_rreg(struct rdna2_softc *sc, bus_size_t off)
{
	if (__predict_false(sc->gfx_off)) {
		rdna2_gfx_refused_say(sc, off, false);
		return (0xffffffff);
	}
	return (rdna2_rreg(sc, off));
}

static inline void
rdna2_gfx_wreg(struct rdna2_softc *sc, bus_size_t off, uint32_t v)
{
	if (__predict_false(sc->gfx_off)) {
		rdna2_gfx_refused_say(sc, off, true);
		return;
	}
	rdna2_wreg(sc, off, v);
}

#endif
