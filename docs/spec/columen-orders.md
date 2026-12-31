# Columen: what cores read of each other without the lock (2026-12-31)

Asked for by the reviewer (A64-3) before the kernel runs on a processor that keeps no order of its own. x86-64 shows every store in the order it was made; arm64 promises nothing that
the code does not ask for.

**The short answer.** Nearly everything cores say to each other is said under the kernel's one lock: the records of what to forget, which thread a core runs, whose registers it has,
the deadlines, the queues, the idle word, the answered bit, the short path. A core that takes the lock sees all that was written by those who had it before, on any processor. So those
protocols do not rest on x86-64's order. What is left is this list.

| Words | Who | Order | Why it is enough |
|---|---|---|---|
| the lock's three (`hal/src/lock.rs`) | every core | a number is taken `Relaxed`; the holder's writes `Release`; looks `Acquire` | the number says nothing of other memory; each holder sees what the one before it wrote. Tried in every run of two cores: `hal/tests/orders.rs` |
| the page the kernel publishes: version, rate, processors (`Kernel::publish_from`) | the kernel writes under the lock, programs read | `Order::InTurn` after the odd version and before the even one; every load of a reader `Acquire` (`columen_abi::rate`) | a reader that saw a new word sees that the version moved. Tried the same way, and with each of the three left out it fails |
| translation tables | the kernel writes under the lock, every processor's walker reads | `Order::BeforeEntries`, `Stored`, `Cleared`, `Code` of `Mem::order` | [columen-arm64-notes.md](columen-arm64-notes.md); the lockstep suite holds the kernel to them |
| `Stopping`: who stops the machine, who runs, whose turn it is at the serial line | every core, also one that cannot have the lock | all `SeqCst` | each side writes one word and then reads the other's: nothing weaker does (C-H4-14) |
| `Wake`: the start of a processor (`why`, `can`, then `said`; `theirs`, then `answers`) | the core that starts it and the one that is started | what is said `Release` after what it speaks of; looks `Acquire` | one writer for each word, and the last one written says that the others are there. One look is `Relaxed`: a core at its own word. **On arm64 orders are not enough:** a core started by `CPU_ON` runs with its caches off until it turns them on, so all it reads before that (its start record, its stack, its first tables) is cleaned to memory first (`DC CVAC` over it, `DSB SY`), and what it writes before that is not read through a stale line |
| an IOMMU's command and event buffers | a core under the lock, the unit | on x86-64 the uncached register write comes after the stores | an arm64 unit (SMMU) needs `DSB ISHST` before its register is written; belongs to that driver |
| a thread's message buffer | the program, and the kernel on whatever core | under the lock for the kernel; the program itself comes and goes through it | what other threads of the program write there meanwhile is the program's own matter: every word is read once |

**Interrupts between cores.** What an interrupt speaks of is written under the lock, and the core that takes it takes the lock before it looks. The interrupt says only "look", and one that comes
early or twice finds nothing. That holds with one condition: the lock is given back later than the interrupt is sent, so the core that was told waits for it. On arm64 the stores
come before the interrupt (`DSB ISHST`, then `ICC_SGI1R_EL1`, then `ISB`), which the hardware layer does in its own `tell`: a `DMB`, or the `Release` of the lock, does not order the write of that register, and without the `DSB` the core that is woken may see old records and halt again.
It is not a case of `Mem::order`, because the interrupt is the hardware layer's to send; its test there watches the order of the two and has a planted fault.

**Counts and statistics.** The kernel's are fields under the lock; no core reads another's without it. The few atomics it has are the words in the list, and the test named below fails for a `Relaxed`
that does not say why.

**Live update** is not built. The words its cores meet by come into this list with it.

**No wake-up is lost.** A core that halts has set its idle word under the lock and looked at its queue after that, with interrupts off until the halt. Whoever gives it something does so under the lock, finds the
word set, and sends the interrupt, which ends the halt.

**The time.** A core reads its counter after it has the lock, and the kernel compares it with what other cores said. On arm64 a counter may be read ahead of the instructions before
it: an `ISB` goes before `CNTVCT_EL0`, or the kernel would find a counter that goes back (`Kernel::went_back`).

**What is checked.** `hal/tests/orders.rs` goes through every run of a small number of steps with real code: who goes next, and which of the values written each load sees. It finds the lock without `Release` or
without `Acquire`, and the page without any of its three. It does not try stores that become visible before their time, which `Release` forbids for everything here. The same file
fails for a `Relaxed` in the kernel's crates that does not say why. An arm64 run on real cores is still wanted for C-H4-3.
