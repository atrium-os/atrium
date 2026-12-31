# Vector registers on Columen (design, 2026-12-31; not reviewed, nothing new built)

Asked for by Shankar on 2026-12-31: which part of the kernel needs SSE, AVX, NEON and the like, or
are they for cells alone? Written by the kernel's thread, the part on cells (§5) with the cells' thread.
Below, *vectors* are all of these registers with the floating-point ones and their control words.

**In short.** The kernel saves and loads them and never calculates with them. A cell may use
whatever the processor has, is told at its start what that is, and works without. The first to gain is
the hash of the store.

## 1. What there is today

- The kernel turns on x87, SSE, AVX and AVX-512 where a processor has them whole (`columen_hal::extended`), and
  nothing else. All processors must have the same ones, or the odd one is left out. Every thread has a page of
  its own for them. A switch saves all of one thread's and loads all of the next one's (`XSAVES`, `XRSTORS`), always
  with one mask (hardware layer spec, §5b).
- The kernel's code is built for `x86_64-unknown-none`, so the compiler puts no vector instruction in it.
- So are all cells. No cell uses vectors, though the kernel would keep them for it, which the
  cells' tour checks with one register.

## 2. The kernel uses none

1. **It has nothing to do with them.** Vectors pay for bulk work: hashes, encryption, sound, pictures. All of that is in
   cells. The kernel's one bulk job is to clear memory, and one string instruction does that.
2. **It would cost every entry.** The program's vectors would have to be saved before the kernel could touch
   one, at each trap and not only at a switch.
3. **It is less to trust.** What the kernel never writes it cannot leave behind for the next program.

*To build:* the image script looks through the finished kernel for a vector instruction and refuses it if there is one
besides the save, the load and what sets them up. The compiler's target promises that today; assembly could break it.
On arm64 the same is to be had from the processor: its access control can make a use in the kernel a fault.

## 3. What a cell is promised

1. **Every trap and every interrupt leaves all vectors and their control words as they were**, whether the core went
   to another thread meanwhile or not. They carry no part of a message.
2. **No other cell sees them.** They are in the thread's own page, which is cleared before the memory is anything else.
3. **A thread starts with all of them in their first state.**
4. **What one processor has, all have.** What a cell was told at its start stays true wherever it runs.

The first three hold today. *To build for the fourth:* the kernel compares the registers that are on, the microcode and the
memory types of its processors, but not which *instructions* they have. The words of CPUID that say so (leaf 1, leaf 7 with its
subleaves) are to be compared like the rest, and an unlike processor left out and said. Its identifier and other
words that differ by nature are not compared. This matters more once threads can move between cores.

## 4. What saving them costs, and no way to opt out

Measured in the cloud (Xeon, 2.1 GHz, a virtual machine; `XSAVEC` and `XRSTOR`, which a program may run and which do the
same work; medians of 2,001, three runs, the quietest; in counts of the time counter):

| what the thread has used | save | load |
|---|---|---|
| nothing | 50 | 56 |
| SSE | 58 | 62 |
| AVX | 72 | 108 |
| AVX-512 | 98 | 138 |
| AVX, then cleared its upper halves (`vzeroupper`) | 58 | 62 |

The processor itself leaves out what was not used. So a thread that uses no vectors pays about 100 counts, 0.05 µs, for a save
and a load, and one with all of AVX-512 about 240. A switch between two cells takes 11.4 µs (on another machine: the Ryzen,
under KVM), so this is about 1 part in 100 of it at most.

**Decided for now: no way for a cell to say that it uses none.** It could save at most those 100 counts, and costs a flag in the
kernel, a case in every switch, and a leak if it is ever wrong. The `lazy` scheme (save only when the next thread touches them) is out for the
same reason and because it has leaked between programs on real processors.

*Owed:* the same numbers on the Ryzen, and the two instructions with cold memory, as a switch meets them.

## 5. Cells

(For the cells' thread to correct. Nothing here is specific to a processor but the examples.)

**Told, not asked.** A cell does not ask the processor. The root task reads once what the processor has *and* the kernel has turned on, in
the runtime's part for the machine, and turns it into a short list of what can be done: `Aes`, `Sha256`, `Wide16`, `Wide32`, `Wide64`. That list goes from start record to start record. A name says what
can be done, not by which instruction, so the same list serves arm64. An empty list is always right.

**Never needed.** Each cell works with an empty list. The boot test runs once with the list emptied.

**The plain code stays, beside the fast code.** The plain code is the one that is read and reviewed. Tests on a host run both on the
published vectors and on random lengths and contents, at every alignment, for each width the host has; a width it does not have is said as *not tested*, not passed over in silence.

**Code for secrets has one rule more.** The plain path of a cipher must take the same time whatever the key: no table looked up
by a secret. A table-driven AES would tell its key to a neighbour on the same core or cache. Where there are no AES instructions, a volume is to use the other
suite, XChaCha20-Poly1305, which has no tables ([tessera-encryption.md](tessera-encryption.md) §5.1). An AES volume brought to such a machine needs a slow AES without tables, or is refused; not decided.

**Where the unsafe code goes.** Services keep `unsafe_code = "forbid"`. The fast functions are one small crate with safe functions
outside. Inside, calling a function built for wider registers is unsafe, and right only if the list says so: the list's type can be made by the
runtime alone, so a call without the feature does not compile. It gets a row of its own in `TRUSTED.md`, which needs Shankar's word.

**The compiler.** Tried with the pinned one (nightly-2026-11-14):

- For `x86_64-unknown-none` a single function with vectors is **refused** (`x86_softfloat_sse`, to become a hard error). Turning them
  on for the whole program with flags only warns today, and is to be refused too. So neither is a way.
- A target of our own, the same but with hardware floating point, works: a small file and `core` built with it (14 s). In such a program SSE2 may be anywhere,
  and wider registers in the functions that ask for them.

So a program is built for one target or the other, as a whole, chosen for each cell. **The kernel, the root task, the loader and the supervisor stay as they are**: they judge others,
small matters more there, and the loader hashes a program once at each start. The store is the first to change.

**What there is to gain** (same machine as §4, the cells' own build settings, 64 KiB at a time, counts for each byte; the fast ones are existing crates, taken only to
see what the processor can do):

| | ours, plain | 16 bytes wide | 32 | 64 | special instructions |
|---|---|---|---|---|---|
| BLAKE3 (store) | 7 to 9 | 1.1 | 0.6 | 0.3 | |
| SHA-256 (loader) | 10 to 16 | | | | 1.3 |

*Not measured:* what part of a read from the store is hashing. By these numbers 64 KiB take 0.2 to 0.3 ms on that machine, and a call to the disk of that size took 0.14 ms on the Ryzen, so it is
probably a large part. Two machines, so it is to be measured in the store before anything is built.

**Stacks.** The kernel puts nothing on a program's stack. A function that keeps 64-byte registers there may use a few KiB; the cells' stacks are 4 to 64 KiB, so the
store's is measured with the fast code in it. A cell has one way in, with the alignment the calling convention wants, which 16-byte registers need; wider ones are aligned by the compiler's own code.

**Order.** 1. Measure the store. 2. The list in the start record. 3. The target, for the store alone. 4. BLAKE3, 32 bytes wide first: most of the gain, on every machine we have. 5. AES with the store's encryption, as part of that step. SHA-256 when a start is seen to wait for it.

## 6. Faults of processors

Some processors have leaked vectors between programs through what they guess. The kernel's rule for these is the one for all faults of processors (hardware layer
spec, Q-13): a table by model, not built yet, and owed before the first boot on a machine with one of them. Two rows are known to belong there; **the details are to be read from the makers' papers when the table is made**:

| | whom | what helps |
|---|---|---|
| Zenbleed (CVE-2023-20593) | AMD, Zen 2 | newer microcode, or a bit in a control register |
| Gather Data Sampling, "Downfall" | Intel, several before 2023 | newer microcode; without it, **AVX left off** |

For the second the kernel's part is easy: the mask is one constant for the machine, and a smaller one is right for every cell, because of §5's *never needed*. The program
must take *what is turned on* for its answer: such a processor goes on saying that it has AVX.

**Time that depends on data.** Newer Intel processors (from Ice Lake on) promise that instructions such as AES take the same time for all
data only while a control bit is set (`DOITM`), and only a kernel can set it. *Proposed:* where the bit is there, every processor sets it at
boot, for all. The kernel cannot know which cell handles secrets, and a call for it would be one more thing to forget. What that costs is not known here: it is measured on the first
such machine, and AMD's, our first hardware, have no such bit. On arm64 a program can set the like for itself.

## 7. What stays off

- **AMX**, Intel's matrix registers: 8 KiB more for each thread, twice the page a thread has for all of them. If somebody needs it: a thread is given it by its owner,
  who pays for the memory, and the processor stops every other thread that tries.
- **Anything new.** The mask is a list of what is known. A new kind of register (Intel's APX has more general ones) is a decision each, with its size against the page.
- **Shadow stacks** are saved by the same instruction but are a question of their own.

## 8. arm64 (rules only; that machine is not designed yet)

- NEON is always there: 32 registers of 16 bytes and two control words, about 530 bytes. Saved and loaded at each switch, as here. The kernel is built without it, and a use there is a fault.
- **SVE** registers have a length that differs between machines, up to 256 bytes each. The kernel can set a shorter one. *Proposed:* off in the first version; later one length for the whole
  machine, the longest that all its processors have, but 64 bytes at most, so that it fits the same page. A cell is told the length.
- **SME**, the matrix unit: as AMX.

## 9. Steps for the kernel, after the review

1. The words of CPUID compared between processors (§3), with a planted unlike one.
2. The image script's look for vector instructions (§2), with a planted one.
3. The promises of §3 in the kernel spec, and a boot test with all registers and both control words over a trap, a timer's interrupt and a switch to a thread that writes them all. Today's test holds one register.
4. `DOITM` where it is (§6).
5. The numbers of §4 on the Ryzen.

None of them changes the ABI's calls.

## 10. Questions for the review

1. Is §3's fourth promise worth leaving a processor out, or is the common part of all processors the better answer?
2. Is it right to have no way to opt out, with numbers from one machine?
3. `DOITM` for all, or not at all until measured?
4. Does the list as a type (§5) really keep the unsafe call right, when the record that carries it is bytes from another cell? The supervisor writes it; a wrong one makes the cell fault or misread nothing: an instruction the processor lacks is a fault, one whose registers are off too.
