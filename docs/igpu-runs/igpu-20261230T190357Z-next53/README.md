# next53, 2026-12-30 19:03Z: stopped in guest 2, no freeze

- Guest 1, a ping lost on purpose: caught.
- Guest 2, ctl3: its job was lost, as before.
- Guest 2, map3 (hq_try 512): attach failed. The KIQ did not answer the first MAP_QUEUES of a compute queue in 100 ms (read pointer 29 of 44, the start of that packet). GFXOFF was not on yet. The graphics queue's MAP_QUEUES had worked.

The driver had never sent SET_RESOURCES, which amdgpu_gfx_enable_kcq sends before it maps compute queues (not for graphics queues). next54 adds it.
The SMU answered at detach and the mode-2 reset went through.
