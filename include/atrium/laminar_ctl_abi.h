/*
 * Atrium Laminar Scheduler Control ABI (Phase 2 — Game Mode & Generic Policy).
 *
 * Companion to docs/spec/game-mode.md §§2.1, 4.1–4.4 and
 * docs/spec/atrium-scheduler-federation.md. Clean-room permissive header for
 * both FreeBSD kernel (`sched_laminar.c`) and userspace consumers (`moderamend`,
 * `frescod`).
 *
 * Devices:
 *   - `/dev/laminar`     : per-thread deadline lane (`LAMIOC_SPONSOR*`, `LAMIOC_UPDATE_FOR`)
 *   - `/dev/laminar-ctl` : capability-gated (`root:_moderamen 0660`) policy cdev
 *                          holding `cdevpriv`-scoped jail weight, placement bias,
 *                          and power posture leases (5–10 s TTL + EOF cleanup).
 *
 * Kernel invariants:
 *   - `jid == 0` (Prison 0) and Tier S1 system control-plane jails are
 *     unconditionally refused from being lowered or housekeeping-fenced.
 *   - Closing `/dev/laminar-ctl` (`cdevpriv` dtor) or TTL expiry automatically
 *     restores `LAMINAR_WEIGHT_DEFAULT` (1024), `LAMINAR_CPUBIAS_DEFAULT`, and
 *     baseline `kern.sched.power_policy`.
 *   - Under Battery Saver (`kern.sched.power_policy <= 2`), `LAMINAR_ACTIVATION_AUTO`
 *     is rejected by the kernel (`EPERM`); only explicit `LAMINAR_ACTIVATION_MANUAL`
 *     may elevate `kern.sched.effective_power_policy`, still clamped by
 *     `kern.sched.energy_cap_mw`.
 *
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */
#ifndef _ATRIUM_LAMINAR_CTL_ABI_H_
#define _ATRIUM_LAMINAR_CTL_ABI_H_

#include <stdint.h>
#ifdef __FreeBSD__
#include <sys/ioccom.h>
#else
#include <sys/ioctl.h>
#endif

#define LAMINAR_CTL_ABI_MAJOR			1
#define LAMINAR_CTL_ABI_MINOR			0

#define LAMINAR_DEV_PATH			"/dev/laminar"
#define LAMINAR_CTL_DEV_PATH			"/dev/laminar-ctl"

#define LAMINAR_SYSCTL_POWER_POLICY		"kern.sched.power_policy"
#define LAMINAR_SYSCTL_EFFECTIVE_POWER_POLICY	"kern.sched.effective_power_policy"
#define LAMINAR_SYSCTL_ENERGY_CAP_MW		"kern.sched.energy_cap_mw"

/* Maximum NUL-terminated jail name length (bytes, including trailing NUL). */
#define LAMINAR_JAIL_NAME_MAX			128

/* Per-jail WFQ weight bounds (`pr_laminar_weight`, §4.1). */
#define LAMINAR_WEIGHT_MIN			16u
#define LAMINAR_WEIGHT_DEFAULT			1024u
#define LAMINAR_WEIGHT_MAX			8192u

/* Canonical five-tier weights (§3). */
#define LAMINAR_WEIGHT_TIER_S1			8192u
#define LAMINAR_WEIGHT_TIER_U0			4096u
#define LAMINAR_WEIGHT_TIER_U1			1024u
#define LAMINAR_WEIGHT_TIER_U2			64u

/* Soft core placement bias (`pr_laminar_cpubias`, §4.2). */
#define LAMINAR_CPUBIAS_DEFAULT			0u
#define LAMINAR_CPUBIAS_PREFER_PERFORMANCE	1u
#define LAMINAR_CPUBIAS_PREFER_HOUSEKEEPING	2u

/* Power posture lease bounds & activation source (§4.4). */
#define LAMINAR_ACTIVATION_AUTO			0u
#define LAMINAR_ACTIVATION_MANUAL		1u
#define LAMINAR_POSTURE_BATTERY_SAVER_MAX	2u
#define LAMINAR_POSTURE_GAME			9u
#define LAMINAR_POSTURE_MAX			10u

/* Bounded lease TTL range (5–10 s). */
#define LAMINAR_TTL_MIN_MS			5000u
#define LAMINAR_TTL_MAX_MS			10000u

/* Request flags (unknown bits must be rejected with EINVAL). */
#define LAM_JAIL_REQ_CLEAR			0x00000001u
#define LAM_POSTURE_FLAG_RELEASE		0x00000001u

/*
 * Live `(Q, T, anchor_ns)` deadline-lane reservation / update descriptor on
 * `/dev/laminar` (matches `LAMIOC_SPONSOR_FOR` / `LAMIOC_WITHDRAW_FOR` / `LAMIOC_ADOPT`).
 */
#ifndef _LAM_LANE_REQ_FOR_DEFINED_
#define _LAM_LANE_REQ_FOR_DEFINED_
struct lam_lane_req_for {
	int32_t  pid;
	int32_t  tid;
	uint64_t q_us;
	uint64_t t_us;
	uint64_t anchor_ns;
};
#endif

/*
 * Per-jail WFQ weight lease request (`LAMIOC_SET_JAIL_WEIGHT`).
 * Keyed by immutable `(jail_name, jail_gen)` rather than recyclable `jid`.
 */
struct lam_jail_weight_req {
	uint32_t struct_size;
	uint32_t flags;				/* 0 or LAM_JAIL_REQ_CLEAR */
	uint64_t jail_gen;			/* immutable jail generation (never 0) */
	uint32_t weight;			/* [16, 8192]; ignored if CLEAR set */
	uint32_t ttl_ms;			/* clamped to [5000, 10000] */
	uint32_t _reserved;			/* must be 0 */
	int32_t  jid_hint;			/* advisory jid (> 0) or 0 */
	char     jail_name[LAMINAR_JAIL_NAME_MAX];
};

/*
 * Per-jail placement bias lease request (`LAMIOC_SET_JAIL_CPUBIAS`).
 * Keyed by immutable `(jail_name, jail_gen)`.
 */
struct lam_jail_cpubias_req {
	uint32_t struct_size;
	uint32_t flags;				/* 0 or LAM_JAIL_REQ_CLEAR */
	uint64_t jail_gen;			/* immutable jail generation (never 0) */
	uint32_t cpubias;			/* LAMINAR_CPUBIAS_* */
	uint32_t ttl_ms;			/* clamped to [5000, 10000] */
	uint32_t _reserved;			/* must be 0 */
	int32_t  jid_hint;			/* advisory jid (> 0) or 0 */
	char     jail_name[LAMINAR_JAIL_NAME_MAX];
};

/*
 * Per-session power posture overlay lease request (`LAMIOC_POSTURE_LEASE`).
 * Layers above `kern.sched.power_policy` without mutating it directly.
 */
struct lam_posture_lease_req {
	uint32_t struct_size;
	uint32_t flags;				/* 0 or LAM_POSTURE_FLAG_RELEASE */
	uint32_t posture;			/* 0..=10 (e.g. LAMINAR_POSTURE_GAME) */
	uint32_t activation_source;		/* LAMINAR_ACTIVATION_{AUTO,MANUAL} */
	uint32_t ttl_ms;			/* clamped to [5000, 10000] */
	uint32_t _reserved;			/* must be 0 */
};

/*
 * Laminar ioctls (group 'L'; 1..=8 already assigned on `/dev/laminar`).
 *   9  : /dev/laminar     (live deadline-lane update on VRR/modeset change)
 *   10..12 : /dev/laminar-ctl (cdevpriv-scoped policy leases)
 */
#define LAMIOC_UPDATE_FOR	_IOW('L', 9,  struct lam_lane_req_for)
#define LAMIOC_SET_JAIL_WEIGHT	_IOW('L', 10, struct lam_jail_weight_req)
#define LAMIOC_SET_JAIL_CPUBIAS	_IOW('L', 11, struct lam_jail_cpubias_req)
#define LAMIOC_POSTURE_LEASE	_IOW('L', 12, struct lam_posture_lease_req)

#endif /* _ATRIUM_LAMINAR_CTL_ABI_H_ */
