# next54, 2026-12-30 19:13Z: stopped in guest 0 (the quick check), no freeze

With SET_RESOURCES the KIQ mapped 4 compute queues (slowest 6.05 ms) and unmapped 3 of them, on pipes 1, 2 and 3 (slowest 1.1 ms). Every HQD matched its MQD (0 differences).
UNMAP_QUEUES for pipe 0 queue 1 then got no answer in 100 ms. That is the pipe the KIQ itself runs on (MEC1 pipe 0 queue 0).
Guess, not proven: the KIQ cannot preempt a queue on its own pipe. Linux is said to keep its KIQ on the last MEC, away from its compute queues (to be checked).
No attach finished, so no arm has a result.
