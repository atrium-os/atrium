# next50, 2026-12-30 18:16Z: stopped in guest 2, no freeze

- Guest 1, a ping lost on purpose (hq_try 128): caught (`PING LOST`, 60, 109767 us); the driver gave GFX up.
- Guest 2, `ctl3`: the job landed (one run). At detach `DisallowGfxOff` was answered, then the mode-2 reset; a second `DisallowGfxOff` about 2 ms after the reset was not answered in 30 s.
- Guest 2, `ping3`: the SMU's mailbox was still busy, so attach was refused. The script named it other-pgoff.

`wake_ping` was not tested on a real wake. The fix: no message after detach's reset, nor at the attach after a clean detach. Next kit: next51.
