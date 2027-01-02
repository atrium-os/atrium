/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_turn.c — owners taking turns on the shader cores (kenv
 * hw.atrium_rdna2.turns, off by default; docs/design/rdna2-shared-gfx-queue.md
 * §9). Without it one owner holds the cores for as long as it has a queue
 * (rdna2_fe.c fe_q_hold). With it every owner may hold queues, and only one
 * owner's work is on the hardware at a time, compute and graphics together,
 * with the cleaner run between owners.
 *
 * An owner is whom the cleaner separates: a jail and uid, or the client
 * node's opener. An account is whom turns are shared among: the app's uid.
 *
 * - While one owner has queues, its submissions go straight to their rings.
 * - While two or more have, one job is on the hardware at a time. The others
 *   wait on their queue (q->wait), and the service task writes the next once
 *   the last one's fence landed (rdna2_turn_run): round robin by account, the
 *   compositor (work through the client node) after every app's turn.
 * - q->seq stays the last number WRITTEN; waiting jobs have the numbers after
 *   it. So what a kill, a reset or a stop does with "up to q->seq" never
 *   reaches a job that did not start.
 * - A holder that others wait behind has turn_ms for a job (turn_comp_ms when
 *   the compositor waits): past it rdna2_turn_check marks its queue, and the
 *   service pass kills it (fe/queue.rs). A queue that is closing has what is
 *   left of that limit, not the whole second a close gives it otherwise. That
 *   kill, and a close's, is one of the free ones; a hang at HANG_MS with others
 *   waiting is not.
 *
 * All state is under hq_mtx. Only the service task (one thread) writes a
 * waiting job or cleans: no ioctl reaches rdna2_turn_run, they only wake it.
 */
#include "rdna2.h"

/* The whole of what a holder wrote while alone, once another waits. */
#define TURN_DRAIN	(4 * SBT_1S)

static bool
turn_is(const struct rdna2_hq *q, uint32_t kind, uint64_t owner)
{
	return (q->owner_kind == kind && q->owner == owner);
}

static bool
turn_node(const struct rdna2_hq *q)
{
	return (q->owner_kind == RDNA2_FE_EXCL_NODE);
}

/* The account: every client-node queue's is one; else the uid, else the jail. */
static uint64_t
turn_acct(const struct rdna2_hq *q)
{
	if (turn_node(q))
		return (1ull << 62);
	if ((uint32_t)q->owner != RDNA2_NO_UID)
		return ((uint32_t)q->owner);
	return (1ull << 61 | q->owner >> 32);
}

/*
 * The i'th live client queue, or NULL: hardware queues, then virtual ones. The
 * ring those run on is no owner's (not held).
 */
static struct rdna2_hq *
turn_q(struct rdna2_softc *sc, u_int i)
{
	struct rdna2_hq *q = sc->hq_live[i];

	return (q != NULL && q->held && q->live ? q : NULL);
}

struct turn_view {
	struct rdna2_hq	*busy;		/* one with work written, not landed */
	bool		 multi;		/* two or more owners have queues */
	bool		 waiting;	/* a job waits on some queue */
	uint32_t	 landed;	/* the fences' sum: it moves as work lands */
};

static void
turn_look(struct rdna2_softc *sc, struct turn_view *v)
{
	struct rdna2_hq *q, *first = NULL;
	u_int i;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	memset(v, 0, sizeof(*v));
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if ((q = turn_q(sc, i)) == NULL)
			continue;
		if (first == NULL)
			first = q;
		else if (!turn_is(q, first->owner_kind, first->owner))
			v->multi = true;
		if (v->busy == NULL && rdna2_hq_busy(q))
			v->busy = q;
		v->waiting |= q->nwait != 0;
		v->landed += rdna2_hq_landed(q);
	}
}

/* A GPU reset is owed: nothing is written until it is done. */
static bool
turn_shut(struct rdna2_softc *sc)
{
	return (sc->gpu_dead || sc->hq_bad != 0 || sc->gq_bad ||
	    sc->clean_reset);
}

/* `q`'s job was just written; `idle`: nothing was on the hardware before. */
static void
turn_wrote(struct rdna2_softc *sc, struct rdna2_hq *q, bool idle)
{
	const uint64_t acct = turn_acct(q);
	struct rdna2_hq *o;
	u_int i;

	if (idle)
		sc->turn_since = sc->turn_moved = sbinuptime();
	sc->turn_no++;
	sc->turn_acct = acct;
	sc->turn_log[sc->turn_no % RDNA2_TURN_LOG] = (struct rdna2_turn_ent) {
	    .no = sc->turn_no, .acct = acct, .slot = q->slot, .seq = q->seq };
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if ((o = turn_q(sc, i)) == NULL)
			continue;
		if (turn_acct(o) == acct)
			o->served = sc->turn_no;
		/* What turns exist to prevent: counted, and never expected. */
		if (!turn_is(o, q->owner_kind, q->owner) && rdna2_hq_busy(o))
			sc->turn_overlap++;
	}
}

/* Root's sysctl turn_log: `out` takes RDNA2_TURN_LOG; oldest first. */
u_int
rdna2_turn_log(struct rdna2_softc *sc, struct rdna2_turn_ent *out)
{
	u_int i, n;

	mtx_lock(&sc->hq_mtx);
	n = (u_int)MIN(sc->turn_no, RDNA2_TURN_LOG);
	for (i = 0; i < n; i++)
		out[i] = sc->turn_log[(sc->turn_no - n + 1 + i) %
		    RDNA2_TURN_LOG];
	mtx_unlock(&sc->hq_mtx);
	return (n);
}

/*
 * A client's submission. Written at once when its owner has the cores to
 * itself, or has them and nobody waits; else it waits on its queue. ENOSPC
 * when the queue's list or ring is full.
 */
int
rdna2_turn_submit(struct rdna2_softc *sc, struct rdna2_hq *q, uint64_t va,
    uint32_t dw, u_int vmid, uint32_t *seq)
{
	struct turn_view v;
	struct rdna2_wait *w;
	bool kick = false;
	int err = 0;

	mtx_lock(&sc->hq_mtx);
	if (!q->live || q->stopping) {
		mtx_unlock(&sc->hq_mtx);
		return (EIO);
	}
	turn_look(sc, &v);
	if (!v.waiting && !turn_shut(sc) && sc->turn_valid &&
	    turn_is(q, sc->turn_kind, sc->turn_owner) &&
	    (!v.multi || v.busy == NULL)) {
		err = rdna2_fe_q_put(sc, q, va, dw, vmid, seq);
		if (err == 0)
			turn_wrote(sc, q, v.busy == NULL);
	} else if (q->nwait == nitems(q->wait))
		err = ENOSPC;
	else {
		w = &q->wait[(q->wait_head + q->nwait) % nitems(q->wait)];
		w->va = va;
		w->dw = dw;
		w->vmid = vmid;
		w->at = sbinuptime();
		w->no = ++sc->turn_jobs;
		q->nwait++;
		*seq = q->seq + q->nwait;
		/* Else the running job's fence queues the task. */
		kick = v.busy == NULL;
	}
	mtx_unlock(&sc->hq_mtx);
	if (kick)
		rdna2_fe_kick(sc, 0);
	return (err);
}

/* Does submission `seq` still wait for its turn? hq_mtx. */
static bool
turn_waits(const struct rdna2_hq *q, uint32_t seq)
{
	return (q->nwait != 0 && (int32_t)(seq - q->seq) > 0);
}

/*
 * A submission that waits: pending, or dead when its turn can never come
 * (the device is dead, or the queue would not take after a GPU reset).
 * false: it was written, so its fence says.
 */
bool
rdna2_turn_state(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq,
    int *state)
{
	bool waits;

	mtx_lock(&sc->hq_mtx);
	waits = turn_waits(q, seq);
	*state = sc->gpu_dead || !q->live ? RDNA2_FE_CQ_DEAD :
	    RDNA2_FE_CQ_PENDING;
	mtx_unlock(&sc->hq_mtx);
	return (waits);
}

/* The hang check's clock stands still while the oldest job waits. */
bool
rdna2_fe_q_waiting(struct rdna2_softc *sc, void *p, uint32_t seq)
{
	bool waits;

	if (!sc->turns || (sc->turn_test & RDNA2_TURN_TEST_CLOCK) != 0)
		return (false);
	mtx_lock(&sc->hq_mtx);
	waits = turn_waits(p, seq);
	mtx_unlock(&sc->hq_mtx);
	return (waits);
}

/* Did rdna2_turn_check find it past its turn's limit, and does it still run? */
bool
rdna2_fe_q_overrun(struct rdna2_softc *sc, void *p)
{
	struct rdna2_hq *q = p;
	bool over;

	if (!sc->turns)
		return (false);
	mtx_lock(&sc->hq_mtx);
	if (!rdna2_hq_busy(q))
		q->overrun = false;	/* it landed meanwhile */
	over = q->overrun;
	mtx_unlock(&sc->hq_mtx);
	return (over);
}

/*
 * The hang check found `p` hung (fe/queue.rs), and resets it next: note
 * whether another account waits behind it. With the default limits that is
 * rare: only one that began to wait in the hang's last moments, since a kill
 * at the limit comes first otherwise.
 */
void
rdna2_fe_q_hung(struct rdna2_softc *sc, void *p)
{
	struct rdna2_hq *o, *q = p;
	u_int i;

	if (!sc->turns)
		return;
	mtx_lock(&sc->hq_mtx);
	for (i = 0; i < nitems(sc->hq_live); i++)
		if ((o = turn_q(sc, i)) != NULL && o->nwait != 0 &&
		    turn_acct(o) != turn_acct(q))
			q->hung = true;
	mtx_unlock(&sc->hq_mtx);
}

/*
 * The queue is stopped (`stop`: for good) or lost: its waiting jobs are never
 * written. The front end fails them.
 */
void
rdna2_turn_drop(struct rdna2_softc *sc, struct rdna2_hq *q, bool stop)
{
	if (!sc->turns)
		return;
	mtx_lock(&sc->hq_mtx);
	q->nwait = 0;
	q->stopping |= stop;
	mtx_unlock(&sc->hq_mtx);
}

/*
 * A queue of `q`'s owner is gone. With the owner's last, the cores no longer
 * count as anyone's: whoever comes next is cleaned for, the same identity
 * given to a new client included. hq_mtx.
 */
void
rdna2_turn_release(struct rdna2_softc *sc, const struct rdna2_hq *q)
{
	struct rdna2_hq *o;
	u_int i;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (!turn_is(q, sc->turn_kind, sc->turn_owner))
		return;
	for (i = 0; i < nitems(sc->hq_live); i++)
		if ((o = turn_q(sc, i)) != NULL && o != q &&
		    turn_is(o, q->owner_kind, q->owner))
			return;
	sc->turn_valid = false;
}

/*
 * Is another account's work on the hardware with `q`'s? Asked just before the
 * kill, never after: once q's job is gone the next account's may be written
 * before the kill is counted. hq_mtx.
 */
bool
rdna2_turn_beside(struct rdna2_softc *sc, const struct rdna2_hq *q)
{
	struct rdna2_hq *o;
	u_int i;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (!sc->turns)
		return (false);
	for (i = 0; i < nitems(sc->hq_live); i++)
		if ((o = turn_q(sc, i)) != NULL &&
		    !turn_is(o, q->owner_kind, q->owner) && rdna2_hq_busy(o))
			return (true);
	return (false);
}

/*
 * Must this kill of `q`'s waves be charged at once, not as one of the free
 * ones? When the hang check found it with others waiting, or their work was
 * on the hardware with it (which turns prevent). A kill at the turn's limit
 * is not: the job may only be slow. hq_mtx.
 */
bool
rdna2_turn_charge_now(struct rdna2_softc *sc, const struct rdna2_hq *q,
    bool beside)
{
	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (!sc->turns)
		return (false);
	if (beside)
		sc->turn_foreign++;
	return (beside || q->hung);
}

/*
 * The limit, before each service pass (so at least every 100 ms). It runs for
 * a waiting job from when it began to wait or the holder's work last moved
 * on, whichever is later. What the holder wrote while it was alone has
 * TURN_DRAIN in all.
 */
void
rdna2_turn_check(struct rdna2_softc *sc)
{
	const sbintime_t now = sbinuptime();
	const struct rdna2_wait *w;
	struct turn_view v;
	struct rdna2_hq *q;
	sbintime_t lim, moved;
	bool over = false;
	u_int i;

	if (!sc->turns)
		return;
	mtx_lock(&sc->hq_mtx);
	turn_look(sc, &v);
	if (v.landed != sc->turn_landed) {
		sc->turn_landed = v.landed;
		sc->turn_moved = now;
	}
	if (v.busy == NULL || !v.multi || turn_shut(sc))
		goto out;
	for (i = 0; i < nitems(sc->hq_live) && !over; i++) {
		if ((q = turn_q(sc, i)) == NULL || q->nwait == 0 ||
		    turn_acct(q) == turn_acct(v.busy))
			continue;
		w = &q->wait[q->wait_head];
		lim = SBT_1MS * (turn_node(q) ? sc->turn_comp_ms : sc->turn_ms);
		moved = MAX(sc->turn_moved, w->at);
		over = now - moved > lim ||
		    now - MAX(sc->turn_since, w->at) > MAX(TURN_DRAIN, lim);
	}
	if (!over)
		goto out;
	for (i = 0; i < nitems(sc->hq_live); i++)
		/*
		 * One being closed is ended by its close, which looks at the
		 * mark (fe_vq_drain): a close is no way to a longer turn.
		 */
		if ((q = turn_q(sc, i)) != NULL && !q->overrun &&
		    !(q->stopping &&
		    (sc->turn_test & RDNA2_TURN_TEST_GRACE) != 0) &&
		    turn_is(q, v.busy->owner_kind, v.busy->owner) &&
		    rdna2_hq_busy(q)) {
			q->overrun = true;
			if (!q->stopping)
				sc->turn_overruns++;
		}
out:
	mtx_unlock(&sc->hq_mtx);
}

/* When the account of `q` was last served: the latest of its queues. */
static uint64_t
turn_served(struct rdna2_softc *sc, const struct rdna2_hq *q)
{
	struct rdna2_hq *o;
	uint64_t s = 0;
	u_int i;

	for (i = 0; i < nitems(sc->hq_live); i++)
		if ((o = turn_q(sc, i)) != NULL &&
		    turn_acct(o) == turn_acct(q) && o->served > s)
			s = o->served;
	return (s);
}

/*
 * Whose job is next: the compositor's unless it had the last turn, else the
 * account served longest ago; within an account the oldest job. `mine`: only
 * the owner the cores were just cleaned for.
 */
static struct rdna2_hq *
turn_pick(struct rdna2_softc *sc, bool mine)
{
	const bool order = (sc->turn_test & RDNA2_TURN_TEST_ORDER) == 0;
	const bool comp = order && sc->turn_acct != 1ull << 62;
	struct rdna2_hq *q, *best = NULL;
	uint64_t s, no, bs = 0, bno = 0;
	bool first, bfirst = false;
	u_int i;

	for (i = 0; i < nitems(sc->hq_live); i++) {
		if ((q = turn_q(sc, i)) == NULL || q->nwait == 0 ||
		    (mine && !turn_is(q, sc->turn_kind, sc->turn_owner)))
			continue;
		first = comp && turn_node(q);
		s = order ? turn_served(sc, q) : 0;
		no = q->wait[q->wait_head].no;
		if (best == NULL || (first && !bfirst) || (first == bfirst &&
		    (s < bs || (s == bs && no < bno)))) {
			best = q;
			bfirst = first;
			bs = s;
			bno = no;
		}
	}
	return (best);
}

/*
 * Give the next turn. From the service task, after its pass: nothing else
 * writes a waiting job, resets a queue as hung or resets the GPU meanwhile.
 */
void
rdna2_turn_run(struct rdna2_softc *sc)
{
	const bool overlap = (sc->turn_test & RDNA2_TURN_TEST_OVERLAP) != 0;
	const struct rdna2_wait *w;
	struct turn_view v;
	struct rdna2_hq *q;
	bool cleaned = false, dropped = false;
	uint64_t owner;
	sbintime_t t0;
	uint32_t kind, seq;
	u_int n;
	int err;

	if (!sc->turns)
		return;
	/*
	 * Nothing waits: GFX is not woken for it. This runs every 100 ms while a
	 * queue is open. A job queued after this look wakes the task again.
	 */
	mtx_lock(&sc->hq_mtx);
	turn_look(sc, &v);
	mtx_unlock(&sc->hq_mtx);
	if (!v.waiting)
		return;
	sx_slock(&sc->reset_sx);
	rdna2_gfx_get(sc);
	mtx_lock(&sc->hq_mtx);
	/* Each round writes or drops a job, or cleans for the next round's. */
	for (n = 0; n < 2 * RDNA2_HQ_ALL * RDNA2_WAIT_N; n++) {
		if (turn_shut(sc))
			break;
		turn_look(sc, &v);
		if (v.busy != NULL && v.multi && !overlap)
			break;		/* its fence queues this task again */
		q = cleaned ? turn_pick(sc, true) : NULL;
		cleaned = false;
		if (q == NULL && (q = turn_pick(sc, false)) == NULL)
			break;
		if (q->blame != 0 && rdna2_banned(sc, q->blame, q->blame_uid)) {
			if (!rdna2_hq_skip(sc, q, q->nwait))
				break;
			q->nwait = 0;
			dropped = true;
			continue;
		}
		if (!overlap && (!sc->turn_valid ||
		    !turn_is(q, sc->turn_kind, sc->turn_owner))) {
			if (v.busy != NULL)
				break;
			/*
			 * Too many failed cleans: nobody gets the cores for a
			 * while. Its jobs fail rather than wait unbounded.
			 */
			if (rdna2_fe_clean_limited(sc)) {
				if (!rdna2_hq_skip(sc, q, q->nwait))
					break;
				q->nwait = 0;
				dropped = true;
				continue;
			}
			kind = q->owner_kind;
			owner = q->owner;
			/* turn_valid false: no submission is written meanwhile. */
			sc->turn_valid = false;
			mtx_unlock(&sc->hq_mtx);	/* q may go away */
			t0 = sbinuptime();
			err = rdna2_fe_handover(sc);
			t0 = sbinuptime() - t0;
			mtx_lock(&sc->hq_mtx);
			if (err != 0)
				break;		/* its GPU reset is owed */
			sc->turn_kind = kind;
			sc->turn_owner = owner;
			sc->turn_valid = true;
			/* Its first graphics job gets the switch sequence. */
			sc->gq_valid = false;
			sc->turn_handovers++;
			sc->turn_us_last = (u_int)(t0 / SBT_1US);
			if (sc->turn_us_last > sc->turn_us_max)
				sc->turn_us_max = sc->turn_us_last;
			cleaned = true;
			continue;
		}
		w = &q->wait[q->wait_head];
		if (rdna2_fe_q_put(sc, q, w->va, w->dw, w->vmid, &seq) != 0)
			break;		/* the ring is full: a fence frees it */
		q->wait_head = (q->wait_head + 1) % nitems(q->wait);
		q->nwait--;
		turn_wrote(sc, q, v.busy == NULL);
	}
	mtx_unlock(&sc->hq_mtx);
	rdna2_gfx_put(sc);
	sx_sunlock(&sc->reset_sx);
	if (dropped)
		rdna2_fe_kick(sc, 0);	/* the next pass fails them */
}
