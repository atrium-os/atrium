# si-privreg under NC pages (module 0166eaea, fresh guest)

The game engine's run saw `ran 0` and INCONCLUSIVE for the direct case.
Here, on a fresh guest with no earlier reset, the same happens
(`pr-new.txt`, si_privreg_diag.c, modes 60 s+ apart):

- default (LRU marker): ran 0, INCONCLUSIVE; twice.
- bypass (marker WRITE_DATA with CACHE_POLICY BYPASS): ran 0xa0, PASS.
- flush (a bound BO freed, so the driver flushes GL2, before the read):
  still ran 0.

The privileged WRITE_DATA hangs the queue; its HQD would not stop and the
recovery does a mode-2 reset (gpu_resets +2 a run), which drops GL2. An
LRU marker under NC pages is a dirty GL2 line at that point, so it is lost;
a later flush has nothing to write back. Under UC (a09c7c6b) it went to
memory at once. Not a ban (none was in force) and not a driver change in
queue or KIQ start-up. The "Device busy" is the probe's second
QUEUE_CREATE after its first queue was lost (stdout was buffered, so
perror printed first); the slot is out of use until a reset, or the
mint's own ban.

Fix: si_privreg.c writes its markers with CACHE_POLICY BYPASS;
`lim-fixed.txt` passes both cases. si_client_test at gfx=1 on 0166eaea:
32 passed (`client-gfx1.txt`).
