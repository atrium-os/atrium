# igpu-20261227T140510Z-resetqprobe: UNMAP_QUEUES with RESET_QUEUES never takes a queue off

Stage 2 of the next33 boot, after igpu-20261227T140435Z-killsib. Verdict: **PASS, 6 of 6 checks** (the probes ran and nothing broke;
the checks do not ask for a particular answer). Module `4d917fa1` (rdna2-resetq-probe 0bf90114f, not on main), 3 runs.

| Probe | KIQ's fence | HQD after 100 ms, 3 runs | Then |
|---|---|---|---|
| 1 PREEMPT, idle compute queue | landed | active | job done |
| 2 RESET, idle compute queue | landed | active | job done |
| 3 RESET, **idle graphics queue** | landed | **active** | job done |
| 4 RESET, hung compute queue | landed | active | the wave kill and dequeue stopped it; EIO |
| 5 RESET, **hung graphics queue** | landed | **active** | one GPU reset (301 to 307 ms); EIO |

- **Graphics:** the KIQ consumes the packet and ignores the reset, idle or hung. PREEMPT with the same fields does take an idle
  graphics queue off (33 logged stops in the two stages), so the packet names the right queue. With next31's 12 forced closes,
  RESET_QUEUES has failed 18 of 18 times on graphics.
- **Compute says nothing about RESET:** its control, PREEMPT on an idle queue, did nothing either. The driver activates compute
  queues by register, not with MAP_QUEUES, so the KIQ's firmware probably does not know them (not checked). The driver never uses
  this packet for compute.
