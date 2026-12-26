# copy1: copy queues for clients, dead ranges, and main's merged driver (2026-12-26, 21:33 to 21:35Z)

One boot of the iGPU guest (gfx1036), on Shankar's yes at 21:14:26Z. Kit
`atrium-gpu-amd/tests/kits/copy1` at rdna2-copy-bound 652e9b9a3: module C
4308140590819ffebb4ced928b70a42c (copy-bound), R c0cce874290ce8b966ce7ae1932abe2e
(rdna2-dead-range 9e8e57202), M 3cd6ea0d42e2f5e55e8020eaca3d5274 (main
48364e010's driver), si-client-test b4949c19, si-leftover 8a740c62, next.sh
2ed5824f. Beside it: Orbis's light 2-core check.

**Verdict: FAIL, 19 of 24.** The copy queues and the merged driver passed
every other check. Of the 5 failures, 3 are the kit's own (stage 6 never ran)
and 2 are unknown until the rerun (the root-only counters).

## Passed
- **Copy queues (module C, copy=1), every arm:** 9c x3 (fills, copies, the
  read-only and unbound refusals, EBUSY on unbinding a BO a pending copy
  writes); 9d (A's copy hangs the engine: A charged and banned, B behind it
  not); 9e x3 (a 1 GiB copy in 32-33 ms, about 31 GB/s, 32 GB/s beside a
  compute job; 16 GiB in flight drains in 0.5 s, under the 30 s cap); 9g
  (A's own close holding the head at the cap is charged to A); 9f (with the
  head moving, nobody is charged: one uncharged reset).
- **The negative control (inject 0x10000, range checks off):** a copy into
  a read-only binding faults and loses its queue, the BO unchanged, another
  VM's copy queue runs on. So in 9c it is the range checks that refuse it.
- **Main's driver (module M):** the plant control counted and zeroed;
  case 8's control landed and B read none; the aperture's controls passed
  both times, none of the six targets was reached, past the end faults, and
  the code-BO target's clear now lands (next26's EINVAL is gone).
- WITNESS clean over all 15 attaches.

## Failed
- **Stage 6 (dead ranges, 3 checks): the self-test never ran.** Client
  mode (client=1) sets gmc to 1, "no self-tests" (rdna2_pci.c), so stage 5b
  is skipped; the kit attached R with client=1. Fixed in the kit (client=0),
  f4da851af. Module R is untested.
- **Root-only counters (2 checks): unknown.** The check judged sysctl's
  exit status and logged nothing, so this run cannot say whether the handler
  refused. From reading sbin/sysctl/sysctl.c (not a result): when a read
  fails, show_var returns 1 without a message, and parse() still returns 0
  for a plain read, so sysctl(8) exits 0 with nothing printed. A correct
  refusal would then make "su nobody sysctl ... && fail" fail, which would
  account for both. The kit now judges what each reader prints (root a
  number; nobody and a jailed root nothing; each with a kern.ostype
  control) and logs every step to rootonly.txt (d073b4fec).
- Stage 6 now also checks that the self-test's result line is in each of
  its three logs, so a stage that does not run says so.
