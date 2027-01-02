# Vector registers on Columen (design, 2026-12-31; reviewed; the kernel's part built the same day, §10)

Asked for by Shankar on 2026-12-31: which part of the kernel needs SSE, AVX, NEON and the like, or
are they for cells alone? Written by the kernel's thread, the part on cells (§5) with the cells' thread.
Below, *vectors* are all of these registers with the floating-point ones and their control words.

**In short.** The kernel saves and loads them and never calculates with them. A cell may use
whatever the machine has. The kernel says what that is, in a page each cell can read, and a cell works without all but the least of it. The first to gain is
the hash of the store.

## 1. What there is today

- The kernel turns on x87, SSE, AVX and AVX-512 where a processor has them whole (`columen_hal::x86_64::extended`), and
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

*Built,* since assembly could break what the compiler's target promises (review):

- The image script (`scripts/columen-vectors.py`) goes through the finished kernel function by function, and refuses it if any but the few that save, load and set up
  holds an instruction that touches this state: x87 and MMX too, and those that only load a control word. A list of who may, not of what
  to look for. What it read must cover every section that can run, whole, so bytes written out by hand or data between functions can't slip by unseen.
  Every jump and call that names its target, every name and each of the processor's 256 entries must be where an instruction that was read begins, so that no bytes run that were read another way.
  A target in a register can't be checked. Writes of CR4 are held to their functions like those of CR0.
  Seven faults put into what it read are its control at every build.
- The kernel for tests that sweeps its memory also makes the processor stop at such an instruction while it is in the kernel (`CR0.TS`), but for the save and the load.
  A smoke image that runs one x87 instruction in the kernel is its control: it stops there with the processor's fault 7.
  A program that is let go with its registers still forbidden faults the same way at its first use, and that kernel then stops and says so. Only an entry from a program and the loop of a waiting core forbid them: an interrupt that finds the kernel at work
  leaves the bit as it was.

On arm64 the same is to be had from the processor: its access control can make a use in the kernel a fault.

## 3. What a cell is promised

1. **Every trap and every interrupt leaves all vectors and their control words as they were**, whether the core went
   to another thread meanwhile or not. They carry no part of a message.
2. **No other cell sees them.** They are in the thread's own page, which is cleared before the memory is anything else.
3. **A thread starts with all of them in their first state.**
4. **What a cell is told is true of every processor.** It stays true wherever the cell runs.

The first three held before; the fourth is *built* (2026-12-31). The kernel compares the registers that are on, the microcode and the
memory types of its processors. Which *instructions* they have it does not compare: it takes the words of CPUID that say so (leaf 1, leaf 7 with its
subleaves) from each processor and keeps **what all of them have** (review: to leave an unlike processor out would cost a core for something most cells never
use). A processor is still left out where nothing in common can be taken: other registers on, another size or
layout of the saved form (leaf 0xD), other microcode. What is not in common is said at boot. A host that changes the processor under a running guest is out of scope.

**Where a cell finds it:** in the rate page, which the kernel writes, seals and every cell reads already: the words that all processors have in common, which registers are on, and
the size of their saved form (`columen_abi::processors`; the bits have names and numbers of our own, so a bit of the processor's that is not on the kernel's list is never handed on,
and one whose registers are off is not set). They are there once every processor that will run does, before the first cell; on a machine without that page a cell does without. So nobody between the kernel and the cell can add to it, and no cell asks its own
processor, which might have more than the others. (A program that asks all the same gets what the core it is on has. It must also ask what is turned on.)

**Who writes a saved form (review, C-VX-1).** The load faults in the kernel if the form is not a right one: a reserved bit in the control word,
a part the mask does not have, another layout, a reserved byte that is not nought. Today only the processor writes it. The kernel
does get over that fault: it loads the first state and stops the thread (hardware layer spec, H3-5). But that is a net and not a check. So the
rule, for the call that will write these registers one day, and for a debugger and a live update: **each of these fields is checked before the write is taken, never left to the load.**
With it goes a test that writes a bad control word. *Owed with that call:* today no call writes them.

**What the save relies on (review).** The processor skips what it thinks the page has already. That is right only
if a core saves nowhere but into the page of the thread it last loaded, and nobody wrote that page in between. For a
thread whose page has nothing yet, the first state is loaded from the kernel's own area, so a page that had
another thread before is never taken for known. Tested: a thread deleted and another made of the same memory, on one core, with the skipping built into the host's model of the processor (`a_page_used_again_is_never_taken_for_the_one_that_was_loaded`); a kernel that leaves the first state out fails it.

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

**Decided (and the review agrees): no way for a cell to say that it uses none.** It could save at most those 100 counts, and costs a flag in the
kernel, a case in every switch, and a leak if it is ever wrong. The `lazy` scheme (save only when the next thread touches them) is out for the
same reason and because it has leaked between programs on real processors.

**On the Ryzen** (9 9900X, 2026-12-31, on the machine itself with no guest; `scripts/columen-vectors-measure`, three runs, the two that agree): a save takes 88 to 132 counts and a load 308,
**whatever the thread has used**, all of AVX-512 as much as nothing. Its counter moves in steps of 44, so the numbers are no finer than that. Together about 440 counts, 0.1 µs, 1 part in
100 of a switch between cells there (50,282 counts). The first run was slower by about a quarter on every line, the hashes too. So on this processor `vzeroupper` gains nothing here, and a way to opt out would have to skip the load to gain anything.
The hashes there, in counts for a byte: BLAKE3 ours 7.8 to 7.9, a library's with SSE 1.6; SHA-256 ours 9.7, with the SHA instructions 1.6.

*Owed:* the two instructions with cold memory, as a switch meets them.

## 5. Cells

(Read and corrected by the cells' thread. Nothing here is specific to a processor but the examples.)

**Told, not asked.** A cell does not ask the processor. The runtime's part for the machine takes the kernel's words out of the rate page (§3) and
makes a short list of what can be done: `Aes`, `Sha256`, `Wide32`, `Wide64`. A name says what
can be done, not by which instruction, so the same list serves arm64. The start record can only take away from it: whoever starts a cell may say *none*, for a test or a doubt, and cannot
grant what the machine has not (review: the first form had the list come from the supervisor, and a wrong one would have made an unsafe call wrong). An empty list is always right, and so is no rate page (a kernel that does not know its clock's rate has none): then the list is empty.
A cell never takes a list from a client or a message; there is no other way to make one.

**Never needed.** Registers of 16 bytes are the floor: both kinds of machine always have them, and a program built for hardware floating point (below) has them
anywhere, whatever the list says. The list is about all beyond that, and each cell works with an empty one. The boot test runs once with the list emptied.

**The plain code stays, beside the fast code.** The plain code is the one that is read and reviewed. Tests on a host run both on the
published vectors and on random lengths and contents, at every alignment, for each width the host has; a width it does not have is said as *not tested*, not passed over in silence.

**Code for secrets has one rule more.** The plain path of a cipher must take the same time whatever the key: no table looked up
by a secret. A table-driven AES would tell its key to a neighbour on the same core or cache. Where there are no AES instructions, a volume is to use the other
suite, XChaCha20-Poly1305, which has no tables ([tessera-encryption.md](tessera-encryption.md) §5.1). An AES volume brought to such a machine needs a slow AES without tables, or is refused; not decided.

**Where the unsafe code goes.** Services keep `unsafe_code = "forbid"`. The fast functions are one small crate with safe functions
outside. Inside, calling a function built for wider registers is unsafe, and right only if the list says so: each item is a type of its own that
the runtime alone can make, from the kernel's words, and the function asks for it, so a call without the feature does not compile. It gets a row of its own in `TRUSTED.md`, which needs Shankar's word.

**The compiler.** Tried with the pinned one (nightly-2026-11-14):

- For `x86_64-unknown-none` a single function with vectors is **refused** (`x86_softfloat_sse`, to become a hard error). Turning them
  on for the whole program with flags only warns today, and is to be refused too. So neither is a way.
- A target of our own, the same but with hardware floating point, works: a small file and `core` built with it (14 s). In such a program SSE2 may be anywhere,
  and wider registers in the functions that ask for them.

So a program is built for one target or the other, as a whole, chosen for each cell. **The kernel, the root task, the loader and the supervisor stay as they are**: they judge others,
small matters more there, and the loader hashes a program once at each start. The store is the first to change. The target's file lies with the cells, and their smoke checks that no other program is built for it.

**What there is to gain** (same machine as §4, the cells' own build settings, 64 KiB at a time, counts for each byte; the fast ones are existing crates, taken only to
see what the processor can do):

| | ours, plain | 16 bytes wide | 32 | 64 | special instructions |
|---|---|---|---|---|---|
| BLAKE3 (store) | 7 to 9 | 1.1 | 0.6 | 0.3 | |
| SHA-256 (loader) | 10 to 16 | | | | 1.3 |

*Not measured:* what part of a read from the store is hashing. By these numbers 64 KiB take 0.2 to 0.3 ms on that machine, and a call to the disk of that size took 0.14 ms on the Ryzen, so it is
probably a large part. Two machines, so it is to be measured in the store before anything is built.

**Stacks.** The kernel puts nothing on a program's stack. A function that keeps 64-byte registers there may use a few KiB; the cells' stacks are 4 to 64 KiB, so the
store's is measured with the fast code in it. It has the most the loader gives, 64 KiB, already: if that is too little, the loader has to change. A cell has one way in, with the alignment the calling convention wants, which 16-byte registers need; wider ones are aligned by the compiler's own code.

**Order.** 1. Measure the store (the cells' thread, after programs from the store), for 64 KiB and for a small read out of a large file, since a blob is hashed whole however little is wanted. 2. The list, from the rate page and the start record. 3. The target, for the store alone. 4. BLAKE3, 32 bytes wide first: most of the gain, on every machine we have. 5. AES with the store's encryption, as part of that step. SHA-256 when a start is seen to wait for it.

## 6. Faults of processors

Some processors have leaked vectors between programs through what they guess. The kernel's rule for these is the one for all faults of processors (hardware layer
spec, Q-13): a table by model, not built yet, and owed before the first boot on a machine with one of them. Two rows are known to belong there; **the details are to be read from the makers' papers when the table is made**:

| | whom | what helps |
|---|---|---|
| Zenbleed (CVE-2023-20593) | AMD, Zen 2 | newer microcode, or a bit in a control register |
| Gather Data Sampling, "Downfall" | Intel, several before 2023 | newer microcode; without it, **AVX left off** |

For the second the kernel's part is easy: the mask is one constant for the machine, and a smaller one is right for every cell, because of §5's *never needed*. AVX can be left off, SSE can't. The program
must take *what is turned on* for its answer: such a processor goes on saying that it has AVX.

**Time that depends on data.** Newer Intel processors (from Ice Lake on) promise that instructions such as AES take the same time for all
data only while a control bit is set (`DOITM`), and only a kernel can set it. *Decided with the review, and built:* where the bit is there, every processor sets it at
boot, for all, reads it back and says how that went; one that refuses it runs all the same (a hypervisor may refuse it). It is tried on the host only: no machine here has the bit. The kernel cannot know which cell handles secrets, and a call for it would be one more thing to forget. What that costs is not known here: it is measured on the first
such machine, and what AMD's, our first hardware, promise is to be read in their manual. On arm64 a program can set the like for itself.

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

## 9. What others will need of the saved form

- **A debugger**, and `ReadRegisters` one day: the values part by part, or in the standard layout the processor's manual gives. Never the raw page: its layout depends on the mask.
- **Live update:** the new kernel keeps the old one's mask and layout. A changed mask is refused until there is a conversion with a test.
- **The FreeBSD personality** puts vectors on the program's stack for a signal, in user mode. It needs the mask and the size of the saved form, which is why both are in the rate page.
- **Protection keys** are off. A kernel that turns them on has one more register that is the program's, and it must be in the mask from the same day.

## 10. Steps for the kernel

All five were done on 2026-12-31.

1. What all processors have in common, taken at boot (§3), in the rate page after the rate's five words. No call changed. The planted unlike one: a smoke image whose second processor says it lacks AES, and every program is then told of no AES.
   The first program checks the words against its own processor's in every smoke boot (`processors-can`).
2. The look for who touches this state and the stop in the sweeping kernel (§2), each with its plants.
3. The boot test `all-registers-kept`: every register and both control words over a trap, and over ten times that the timer gives the core to a thread that writes them all, which finds its own again too.
   A kernel that saves no AVX fails it. The page used again (§3). *Left:* the rule C-VX-1, which has nothing to hold on to before a call writes these registers.
4. `DOITM` where it is (§6).
5. The numbers of §4 on the Ryzen.

On that machine under KVM the kernel's smoke passed 289 of 289 three times at 7b8d14d08, with AVX-512 on. It names no setting for step 4.

## 11. The review (2026-12-31)

Read at 2c257a2a1: nothing High in it as written. What came of it is in the text: C-VX-1 (who writes a saved form), the common part in place of leaving a processor out, what the save relies on, the list that nobody can add to, the look by function, and §9.
The kernel's thread chose the rate page where the review had each cell ask its own processor as well: that answers for one core, and here the kernel has asked them all.

## arm64

The same rule holds on arm64: the kernel names no vector, floating-point,
SVE or SME register, nor `FPCR` or `FPSR`. The processor does not keep it to that: `CPACR_EL1.FPEN = 01` traps
these at EL0 only, `00` and `10` at EL0 and EL1, `11` nowhere, and no value traps EL1 alone (the ARM thread's
finding, 2026-12-31; this page said otherwise until then). So the check of the whole image below is the guard, and
only a kernel that sweeps its whole state can afford one at run time (`00` at each entry, `11` before a thread's
registers are loaded; proposed). The kernel is built for `aarch64-unknown-none-softfloat`: the
hard-float target lets the compiler use NEON for copies, which the first
upper-half boot found (2026-12-31). `scripts/columen-vectors-aarch64.py`
reads the disassembly of every executable section but the program EL0 runs
and refuses: a section not covered word by word; a word shown as data
anywhere but the Image header's 64 bytes (the entry makes its constants with
`MOVZ`/`MOVK`, so the code holds no literal pool, and a vector instruction
hidden as data cannot pass); a word whose encoding class is not data
processing on immediates or general registers, a branch or system
instruction, or a load or store of general registers (an allow-list of
classes, so floating point, Advanced SIMD, SVE, SME and the unallocated ones
are refused whatever they are called); an `MRS` or `MSR` of `SVCR`,
`SMCR_ELx`, `ZCR_ELx`, `TPIDR2_EL0`, `FPCR` or `FPSR` by number, and
`SMSTART`/`SMSTOP`; and an operand naming such a register.
`scripts/columen-smoke-aarch64.sh` runs it on every image it boots, and once
with each of five planted faults (a name, a data word, a class, a system
register, a gap), each of which it must refuse. The old hard-float build is
refused 647 times. The allow-list of instructions, as on x86-64, comes with
the thread switch, the first code that may name these registers.
