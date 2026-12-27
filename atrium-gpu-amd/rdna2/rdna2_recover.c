/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_recover.c — a GFX reset under open clients (docs/spec/
 * atrium-gpu-amd-rdna2.md §5, "Recovery while clients are open").
 *
 * Some failures leave GC in a state only a reset clears: a TLB flush that
 * never acked (hub_wedged), a copy engine that would not freeze
 * (sdma_wedged), an HQD that would not stop (hq_bad). Before, they made
 * the device refuse client work until the mode-2 reset at detach, which
 * needs every client gone. Here the reset happens under the clients,
 * the way amdgpu's mode-2 recovery does (sienna_cichlid_mode2_*): the
 * engines are stopped, our PSP ring and TMR go, the SMU resets GFX, the
 * PSP loads every GFX/SDMA image again and autoloads the RLC, GFXHUB's GART
 * and every live VMID's context are programmed again, and the MEC and
 * SDMA start with each live queue's HQD or ring empty.
 *
 * What clients keep: their VMs (the page tables are in the carve-out,
 * which the reset leaves alone), BOs and queues. What they lose: every
 * submission that had not landed, which fails with EIO (each queue's dead
 * range). The queues take new work at once.
 *
 * Every client entry point that touches the GPU holds reset_sx shared
 * (rdna2_fe.c); the reset holds it exclusive, so no ioctl is half way
 * through a register sequence while GC goes down. It runs on the client
 * node's service task, after a service pass, and the pass runs again
 * after it, so dropped work fails at once.
 *
 * A reset that fails, or a fourth in a minute, leaves the device dead:
 * client work is refused with EIO and GC is not touched again until
 * detach. A reset that only minted clients owed (their queues stuck,
 * nothing else wrong, however many) is not counted: each culprit's jail and
 * its person's uid are banned for a minute instead (no new queue, mint or
 * submission, also on queues they already had), and past RDNA2_CHARGED_MAX
 * such resets a minute every minted client's submissions and mints wait a
 * minute (the client node's do not). So minted clients cost others at most
 * RDNA2_CHARGED_MAX resets a minute plus the work already queued when the
 * pause began, never the device.
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#define RECOVER_WINDOW_S	60	/* three resets in this window: dead */
#define RDNA2_BAN_S		60	/* a client that owed a reset: no new queues */

#define RDNA2_CHARGED_MAX	4	/* charged resets a minute, then minting pauses */

/*
 * Was `at` (ticks) in the last `s` seconds? Unsigned: a signed difference
 * turns negative once ticks has moved on by 2^31 (25 days at 1000 Hz), and
 * an old ban would read as live again.
 */
bool
rdna2_within(int at, u_int s)
{
	return ((u_int)ticks - (u_int)at < s * (u_int)hz);
}

static bool
ban_live(struct rdna2_softc *sc, u_int i)
{
	return (sc->banned[i].who != 0 &&
	    rdna2_within(sc->banned[i].at, RDNA2_BAN_S));
}

/* A jail as itself, a uid with bit 32 set: one ban list for both. */
static int64_t
uid_tag(uint32_t uid)
{
	return ((int64_t)1 << 32 | uid);
}

static bool
ban_has(struct rdna2_softc *sc, int64_t who)
{
	u_int i;

	for (i = 0; i < nitems(sc->banned); i++)
		if (sc->banned[i].who == who && ban_live(sc, i))
			return (true);
	return (false);
}

/* Is the jail or the uid banned (it owed a reset in the last minute)? hq_mtx. */
bool
rdna2_banned(struct rdna2_softc *sc, int32_t jail, uint32_t uid)
{
	return ((jail != 0 && ban_has(sc, jail)) ||
	    (uid != RDNA2_NO_UID && ban_has(sc, uid_tag(uid))));
}

/* Are mints paused (too many charged resets in the last minute)? hq_mtx. */
bool
rdna2_mint_paused(struct rdna2_softc *sc)
{
	return (sc->mint_paused_at != 0 &&
	    rdna2_within(sc->mint_paused_at, RDNA2_BAN_S));
}

/*
 * Ban `who`. When every entry is live (one reset can name 33 jails and
 * their uids, and a minute holds four), the oldest jail ban goes first:
 * uid bans are what bound one person, so they are kept longest.
 */
static void
recover_ban(struct rdna2_softc *sc, int64_t who)
{
	const u_int n = nitems(sc->banned);
	u_int i, pass, pick = n;

	for (i = 0; i < n && pick == n; i++)
		if (sc->banned[i].who == who || !ban_live(sc, i))
			pick = i;
	/* All live: the oldest jail entry, else the oldest uid entry. */
	for (pass = 0; pass < 2 && pick == n; pass++)
		for (i = 0; i < n; i++)
			if (((sc->banned[i].who >> 32) != 0) == (pass == 1) &&
			    (pick == n || sc->banned[i].at - sc->banned[pick].at < 0))
				pick = i;
	sc->banned[pick].who = who;
	sc->banned[pick].at = ticks != 0 ? ticks : 1;
}

/* One charged event: four a minute (or one during a pause) pause minting. */
static void
recover_tick(struct rdna2_softc *sc)
{
	u_int i, recent = 0;

	for (i = nitems(sc->charged_ticks) - 1; i > 0; i--)
		sc->charged_ticks[i] = sc->charged_ticks[i - 1];
	sc->charged_ticks[0] = ticks != 0 ? ticks : 1;
	for (i = 0; i < nitems(sc->charged_ticks); i++)
		if (sc->charged_ticks[i] != 0 &&
		    rdna2_within(sc->charged_ticks[i], RDNA2_BAN_S))
			recent++;
	/* >=: a charged event during a pause extends it. */
	if (recent >= RDNA2_CHARGED_MAX || sc->culprits_more)
		sc->mint_paused_at = ticks != 0 ? ticks : 1;
}

static void
recover_ban_app(struct rdna2_softc *sc, int32_t jail, uint32_t uid)
{
	recover_ban(sc, jail);
	if (uid != RDNA2_NO_UID)
		recover_ban(sc, uid_tag(uid));
}

/*
 * q's waves had to be killed: its work hung (4 s), or would not end in the
 * time a close gives it (1 s). The other clients wait that long, so an account gets
 * RDNA2_KILL_FREE a minute and is banned at the next one, like one that owed
 * a reset. The account is the person's uid, else the jail, so a new client of
 * the same person does not start again at none.
 *
 * Only a queue made after the account's last counted kill counts: an app
 * that exits with many busy queues, or a session that ends with several such
 * apps, is one event, while a loop of hang and close has to make new queues.
 * No minting pause: nobody else's work was lost. hq_mtx.
 */
void
rdna2_kill_note(struct rdna2_softc *sc, const struct rdna2_hq *q)
{
	const u_int n = nitems(sc->kills);
	int64_t who = q->blame_uid != RDNA2_NO_UID ? uid_tag(q->blame_uid) :
	    q->blame;
	u_int i, age, oldest = 0, pick = 0;
	bool charge;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (q->blame == 0)		/* the kernel's or the client node's */
		return;
	/* Its entry, else a free one, else the one longest without a kill. */
	for (i = 0; i < n; i++) {
		if (sc->kills[i].who == who) {
			pick = i;
			break;
		}
		age = sc->kills[i].who == 0 ? ~0u :
		    (u_int)(ticks - sc->kills[i].at[0]);
		if (age > oldest) {
			oldest = age;
			pick = i;
		}
	}
	if (sc->kills[pick].who != who) {
		memset(&sc->kills[pick], 0, sizeof(sc->kills[pick]));
		sc->kills[pick].who = who;
	} else if (rdna2_within(sc->kills[pick].at[0], RDNA2_BAN_S) &&
	    q->made_at - sc->kills[pick].at[0] < 0)
		return;
	charge = sc->kills[pick].n == RDNA2_KILL_FREE &&
	    rdna2_within(sc->kills[pick].at[RDNA2_KILL_FREE - 1], RDNA2_BAN_S);
	for (i = RDNA2_KILL_FREE - 1; i > 0; i--)
		sc->kills[pick].at[i] = sc->kills[pick].at[i - 1];
	sc->kills[pick].at[0] = ticks;
	if (sc->kills[pick].n < RDNA2_KILL_FREE)
		sc->kills[pick].n++;
	sc->hang_kills++;
	if (!charge || (sc->inject & RDNA2_INJECT_NO_CHARGE) != 0)
		return;
	recover_ban_app(sc, q->blame, q->blame_uid);
	sc->kill_charges++;
	sc->charge_uid = q->blame_uid;
	device_printf(sc->dev, "recover: more than %d hung queues killed in "
	    "%d s, charged to jail %d (ban tag %d) uid %d: no queue "
	    "or mint for %d s\n", RDNA2_KILL_FREE, RDNA2_BAN_S,
	    q->blame < 0 ? 0 : q->blame, q->blame, (int)q->blame_uid,
	    RDNA2_BAN_S);
}

/* A charged reset: ban its culprits; too many a minute pause minting. */
static void
recover_charge(struct rdna2_softc *sc)
{
	u_int i, k;
	bool any_ran = false;

	/*
	 * A queue that ran nothing since the last reset can't have hung the
	 * CP: when one that did is among the culprits, the idle ones are let
	 * off (so a hostile app can't get its neighbours banned). With none
	 * that ran, every one is charged: never an anonymous reset.
	 */
	for (i = 0; i < sc->nculprits; i++)
		any_ran |= sc->culprit[i].ran;
	for (i = k = 0; i < sc->nculprits; i++)
		if (!any_ran || sc->culprit[i].ran)
			sc->culprit[k++] = sc->culprit[i];
	sc->nculprits = k;
	for (i = 0; i < sc->nculprits; i++) {
		recover_ban_app(sc, sc->culprit[i].jail, sc->culprit[i].uid);
		sc->reset_charges++;
		sc->charge_uid = sc->culprit[i].uid;
	}
	recover_tick(sc);
}

void
rdna2_charge_copy(struct rdna2_softc *sc, int32_t jail, uint32_t uid,
    bool wedged)
{
	u_int i;

	mtx_lock(&sc->hq_mtx);
	if (!wedged) {
		if (jail != 0) {
			recover_ban_app(sc, jail, uid);
			recover_tick(sc);
			device_printf(sc->dev, "recover: a copy-engine reset, "
			    "charged to jail %d (ban tag %d) uid %d: no queue "
			    "or mint for %d s\n", jail < 0 ? 0 : jail, jail,
			    (int)uid, RDNA2_BAN_S);
		}
	} else if (jail == 0)
		sc->sdma_anon = true;
	else {
		sc->sdma_charged = true;
		for (i = 0; i < sc->nculprits; i++)
			if (sc->culprit[i].jail == jail && sc->culprit[i].uid == uid)
				break;
		if (i == nitems(sc->culprit))
			sc->culprits_more = true;
		else if (i == sc->nculprits) {
			sc->culprit[i].jail = jail;
			sc->culprit[i].uid = uid;
			sc->culprit[i].ran = true;	/* its own copy work wedged it */
			sc->nculprits++;
		}
	}
	mtx_unlock(&sc->hq_mtx);
}

/* Is a reset owed? *why names the cause. */
bool
rdna2_recover_needed(struct rdna2_softc *sc, const char **why)
{
	if (sc->gpu_dead || !sc->fe_on)
		return (false);
	if (atomic_readandclear_int(&sc->recover_req) != 0) {
		*why = "asked for (sysctl recover)";
		return (true);
	}
	if (sc->hub_wedged) {
		*why = "a TLB flush timed out";
		return (true);
	}
	if (sc->sdma_wedged) {
		*why = "the copy engine would not reset";
		return (true);
	}
	if (sc->hq_bad != 0) {
		*why = "a compute queue's HQD would not stop";
		return (true);
	}
	if (sc->gq_bad) {
		*why = "the graphics queue would not stop or reset";
		return (true);
	}
	return (false);
}

/*
 * Give up: nothing touches GC again; client work fails with EIO. Bus
 * mastering goes off first, so nothing the GPU still holds (GL2 lines of
 * any client) can reach memory again; then pages parked for a GL2 flush
 * may go back to the system.
 */
static void
recover_dead(struct rdna2_softc *sc)
{
	u_int i;

	pci_disable_busmaster(sc->dev);
	atomic_thread_fence_rel();
	sc->gpu_dead = true;
	mtx_lock(&sc->inv_mtx);
	sc->hub_wedged = true;		/* every flush fails at once */
	mtx_unlock(&sc->inv_mtx);
	mtx_lock(&sc->sdma_mtx);
	sc->sdma_wedged = true;		/* no copy work, no engine writes */
	mtx_unlock(&sc->sdma_mtx);
	mtx_lock(&sc->hq_mtx);
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if (sc->hq_live[i] != NULL)
			sc->hq_live[i]->live = false;	/* stops skip the HQD */
		sc->hq_live[i] = NULL;
	}
	sc->mec_on = false;
	sc->db_on = false;
	mtx_unlock(&sc->hq_mtx);
	rdna2_fe_gl2_unpark(sc, true);
}

/*
 * Reset GFX under the open clients and bring every engine back. From the
 * service task only. 0: done, the clients' queues run on. EIO: the device
 * is dead (recover_dead).
 */
int
rdna2_recover(struct rdna2_softc *sc, const char *why)
{
	struct timeval t0, t1;
	bool sdma_was;
	u_int i, recent = 0, queues = 0;
	bool charged, driver;
	int err, err2, ms;

	/*
	 * Only minted clients' queues stuck and nothing else is wrong: the
	 * reset is charged to every one of them. They are banned instead of
	 * the reset being counted, so no client can make the driver give the
	 * GPU up for everyone.
	 */
	mtx_lock(&sc->hq_mtx);
	charged = !sc->recover_anon && (sc->nculprits > 0 || sc->culprits_more) &&
	    !sc->hub_wedged &&
	    (!sc->sdma_wedged || (sc->sdma_charged && !sc->sdma_anon));
	if (charged)
		recover_charge(sc);
	for (i = 0; charged && i < sc->nculprits; i++)
		/* A jail-0 mint is tagged negative: its own ban, apart from other mints. */
		device_printf(sc->dev, "recover: %s, charged to jail %d (ban tag "
		    "%d) uid %d: no queue or mint for %d s\n", why,
		    sc->culprit[i].jail < 0 ? 0 : sc->culprit[i].jail,
		    sc->culprit[i].jail, (int)sc->culprit[i].uid, RDNA2_BAN_S);
	if (charged && rdna2_mint_paused(sc))
		device_printf(sc->dev, "recover: %d charged resets in %d s: "
		    "minting paused for %d s\n", RDNA2_CHARGED_MAX, RDNA2_BAN_S,
		    RDNA2_BAN_S);
	sc->nculprits = 0;
	sc->culprits_more = false;
	sc->sdma_charged = sc->sdma_anon = false;
	sc->recover_anon = false;
	/* A failed clean's reset: bounded by RDNA2_CLEAN_FAULTS_MAX instead. */
	driver = sc->recover_driver;
	sc->recover_driver = false;
	mtx_unlock(&sc->hq_mtx);
	for (i = 0; !charged && !driver && i < nitems(sc->reset_ticks); i++)
		if (sc->reset_ticks[i] != 0 &&
		    rdna2_within(sc->reset_ticks[i], RECOVER_WINDOW_S))
			recent++;
	if (recent == nitems(sc->reset_ticks)) {
		device_printf(sc->dev, "recover: %s, but %u resets in the last "
		    "%d s: giving up; client work fails until detach\n", why,
		    recent, RECOVER_WINDOW_S);
		recover_dead(sc);
		return (EIO);
	}
	getmicrouptime(&t0);
	sx_xlock(&sc->reset_sx);
	rdna2_gfx_get(sc);		/* GFX up: no GFXOFF under the reset */
	sc->recovering = true;
	for (i = 0; i < nitems(sc->hq_live); i++)
		if (sc->hq_live[i] != NULL)
			queues++;
	device_printf(sc->dev, "recover: %s; resetting GFX under %u open "
	    "compute queue(s)\n", why, queues);

	/* Stop: copy engine, MEC; what already landed is counted. */
	sdma_was = rdna2_sdma_quiesce(sc);
	mtx_lock(&sc->hq_mtx);
	rdna2_mec_disable(sc);
	mtx_unlock(&sc->hq_mtx);
	(void)rdna2_ih_drain(sc, NULL);

	/* Reset and reload, as at attach (BAR0 stays mapped). */
	rdna2_psp_unload(sc);
	err = rdna2_gfx_reset(sc, "recovery");
	if (err == 0)
		err = rdna2_psp_reload(sc);
	if (err == 0) {
		pause("rdna2rl", hz / 10);	/* RLC autoload, as at attach */
		if (!rdna2_rlc_running(sc))
			err = EIO;
	}
	/* Memory first: GFXHUB's GART, then every client VMID. */
	if (err == 0)
		err = rdna2_gfxhub_restore(sc);
	if (err == 0) {
		sx_xlock(&sc->vm_sx);
		err = rdna2_vm_restore(sc);
		sx_xunlock(&sc->vm_sx);
	}
	/* Engines: a queue that will not take fails alone. */
	err2 = 0;
	if (err == 0) {
		err2 = rdna2_hq_restore(sc);
		rdna2_sdma_restore(sc, sdma_was);
	}
	if (err == 0 && sc->gfxoff_on)
		rdna2_gfxoff_rlc(sc, true);	/* the reset cleared it */
	/*
	 * That the reset dropped GL2 is not taken on trust: a flush on the
	 * KIQ, now running again. Only a recovery that got this far counts
	 * as a flush for a free waiting on one (gpu_resets_ok); parked pages
	 * go back after fe_task's next flush (fe_gl2_drain).
	 */
	if (err == 0 && (err = rdna2_gl2_flush_once(sc, true)) != 0)
		device_printf(sc->dev, "recover: the GL2 flush after the reset "
		    "failed (%d)\n", err);
	if (err != 0)
		recover_dead(sc);
	else
		atomic_add_rel_int(&sc->gpu_resets_ok, 1);
	sc->gpu_resets++;
	if (!charged && !driver) {
		for (i = nitems(sc->reset_ticks) - 1; i > 0; i--)
			sc->reset_ticks[i] = sc->reset_ticks[i - 1];
		sc->reset_ticks[0] = ticks != 0 ? ticks : 1;
	}
	sc->recovering = false;
	if (err == 0)
		rdna2_gfx_put(sc);	/* dead: GFX stays held on */
	sx_xunlock(&sc->reset_sx);
	getmicrouptime(&t1);
	ms = (int)((t1.tv_sec - t0.tv_sec) * 1000 +
	    (t1.tv_usec - t0.tv_usec) / 1000);
	device_printf(sc->dev, "recover: %s in %d ms (reset %u)%s; %s\n",
	    err == 0 ? "done" : "FAILED", ms, sc->gpu_resets,
	    err2 != 0 ? ", a queue would not take" : "",
	    err == 0 ? "unlanded work fails with EIO, queues run on" :
	    "client work fails until detach");
	return (err);
}
