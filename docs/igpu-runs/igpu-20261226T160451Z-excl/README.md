# next19 rerun: one owner at a time, cleaner faults (2026-12-26, 16:02Z)

Kernel ATRIUM (INVARIANTS+WITNESS) f9fd2972; module 92622870
(`rdna2-shared-gq` 6e79613e4); si-leftover 0176574a; executor ea59a27f;
driver dc58ef09. There was no panic and no WITNESS line.

- **Client node:** host crw------- root:wheel; none in an atrium_app (22)
  devfs. PASS.
- **si_client_test:** 39/39 PASS. Its several VMs in one process are one
  owner.
- **Cleaner on, compute:**
  - every lds kind is now conclusive (two 64 KiB workgroups resident
    together, both CUs), with 0 words leaked in cases 2 and 3;
  - gpr cases 2 and 3 show 0 words;
  - gpr64-shared case 2 shows 0 words. Its case 3 writer child exited
    1, as it also did in the control.
- **Cleaner skipped (inject 0x100):** every kind leaks in cases 2, 3 and
  4.
- **On the graphics queue the cleaner times out (ETIMEDOUT) on almost
  every handover.** One clean landed, at the rows run. Each time:
  - the fault was logged as a driver fault, with nothing charged;
  - the graphics queue would not stop, and a reset followed;
  - the device lived through all seven resets, because driver-fault
    resets are off the give-up count;
  - si_leftover case 4 got EIO, and Ludus batch failed. Rows (depth)
    passed.
- **One owner (excl): PASS.**
  - a second VM of the same process is let in;
  - a minted B gets EUSERS after 2999 ms;
  - the handover cleans;
  - a killed busy owner leaves 0 words.
- **inject 0x200:** EIO, excl_n 0, next queue made. PASS.
- **inject 0x400:** EIO, no clean. PASS.
- **inject 0x800 (hang): PASS.**
  - three driver faults, each reset with clean_owed still 1, and the
    device lived;
  - the fourth was refused in 1 ms;
  - 61 s after the first fault, a clean landed before the queue was
    let in.
  - The "charged: 3" line matched the fault message's own "not charged
    to" text. No reset was charged.
