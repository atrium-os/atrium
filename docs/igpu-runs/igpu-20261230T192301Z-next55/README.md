# next55, 2026-12-30 19:23Z: why the KIQ got stuck; no freeze

GFXOFF was never allowed.
- Guest 2 (KIQ on MEC1 pipe 0 queue 0, pipe 0's queues last): 12 unmaps on pipes 1 to 3, queue numbers 0 to 3, worked. The first on the KIQ's own pipe (0.1, the 13th) hung: ACTIVE 1, DEQUEUE_REQUEST 0x101, HQ_STATUS0 0x40000000. In next54 the same queue hung as the fourth. So it is the shared pipe, not the queue number or the count.
- Guest 0 (KIQ on MEC2 pipe 1 queue 0, where amdgpu puts it): the KIQ never fetched (read pointer 0) and CP_HQD_EOP_BASE_ADDR and EOP_CONTROL did not hold their values. MEC2 does not appear to run here; why is not known.
- Guest 1 (old against new queue setup) was skipped. Whether the new setup keeps the first job after idle is not tested yet.
