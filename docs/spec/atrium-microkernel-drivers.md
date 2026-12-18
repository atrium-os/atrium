# Drivers on the Atrium microkernel: low power by default, full speed on demand

**Status: draft spec, 2026-12-18.** Nothing is built. Shankar: "can you design the driver
architecture to save power and yet be performant when necessary?"

**Builds on:** [atrium-microkernel.md](atrium-microkernel.md) §6 (drivers as cells,
restart by epoch), §5.5–5.6 (async first, rings, wait hints), §11a (power cell, Core and
Platform objects); [power-and-sleep.md](power-and-sleep.md) (Moderamen owns policy,
inhibitor leases, under 5 wakeups a second); [atrium-power-posture.md](atrium-power-posture.md)
(one posture knob, energy cap split by `water_fill`, "generic above the line, per-device
below"); [energy-policy.md](energy-policy.md) ("coordinated, not coupled").

## 1. Short answer

- **Every device sits in the lowest power state that meets the needs of whoever is using
  it right now, and nothing else.** "Needs" are explicit: a client holds an **activity
  lease** on a device, and each lease says how fast an answer it needs (latency) and how
  much work it brings (throughput). No leases, no reason to be awake.
- **Each driver publishes a power table**: its states, what each costs in power, and how
  long it takes to enter and leave. A shared state machine in the driver kit picks the
  state from the leases and the table; the driver only implements "go to this state".
- **Speed comes from three moves**: *boost* (an interactive request jumps straight to full
  power), *predictive wake* (the first sign of use, such as a touch or a lid opening,
  starts waking what will be needed before the request arrives), and *adaptive
  interrupt/polling* (interrupts when quiet, polling under heavy load, within a budget).
- **Power comes from four moves**: *deep idle when unleased*, *batching* background work
  until the device is awake anyway, *coalescing* interrupts and doorbells, and *warm
  resume* (a device's prepared state kept as a sealed object, so waking it is cheap and
  therefore safe to do often).
- **Coordinated, not coupled**: the power cell publishes posture, energy cap and system
  state; each driver acts on them with its own mechanism. No global controller reaches
  into drivers.
- **Everything is attributable**: every lease has a holder, so "what is keeping the GPU
  awake" and "which app used this much battery" have exact answers, in Curia and on the
  command line.

## 2. Device power states

### 2.1 Common levels

Every driver maps its hardware onto five common levels. A driver may have several real
states inside one level.

| level | meaning | examples |
|---|---|---|
| **Run** | full performance, all clocks up | GPU at high clocks, NVMe PS0, NIC fully active, Wi-Fi awake |
| **Ready** | working, but trimmed: lower clocks, links in fast-exit low power | GPU at low clocks, NVMe PS1–2, PCIe ASPM L0s/L1, display with panel self-refresh, Wi-Fi power save between beacons |
| **Doze** | not working, state kept, wakes in micro- to milliseconds | GPU GfxOff, NVMe non-operational PS3, PCIe L1.2, USB selective suspend, audio codec in low power |
| **Sleep** | state saved by the driver, device in D3hot or equivalent; wakes in milliseconds | NVMe PS4, NIC D3hot with wake-on-LAN, display off |
| **Off** | power removed (D3cold, power domain off); wake means re-initialise from warm state (§6) | GPU BACO or D3cold, Wi-Fi radio off, unused controllers |

### 2.2 The power table

Each driver states, per real state: level, typical power, entry latency, exit latency,
whether it can raise a wake event, and what it loses (nothing, caches, link training,
firmware state). Values come from the device (NVMe power state descriptors, PCIe L1
substate latencies, the GPU's SMU) or from a **per-device calibration file**, measured
once per model, as atrium-power-posture.md §4.1 already does for posture. The table is
data; the policy that reads it is shared code.

## 3. Activity leases

### 3.1 What a lease is

A lease is a capability to a small object the driver hands out, carrying:

| field | meaning |
|---|---|
| holder | the badge of the client (person, persona, app) |
| latency tolerance | how long the holder can wait for the device to answer: e.g. 1 ms (audio), 16 ms (a frame), 100 ms (a file open), 10 s (background sync) |
| throughput class | idle, light, bulk, or streaming at a rate |
| priority class | realtime, interactive, normal, background |
| deadline, optional | finish-by time for background work (§5.1) |

A request on the device's ring names the lease it is made under. Requests without a lease
run at the lowest class.

### 3.2 Choosing the state

The driver kit picks **the lowest-power state whose exit latency fits the tightest
latency tolerance among active leases, and whose capacity covers their combined
throughput**, then adjusts by posture:

- *performance* posture: one level higher than needed (spend granted headroom on speed);
- *balanced*: as computed;
- *powersave*: allow one level lower if every holder's latency tolerance still fits.

The energy cap from the power cell is a ceiling over all of this: a device asked to run
above its share of the cap runs at its share, and reports the shortfall so the power cell
can re-split (`water_fill`).

### 3.3 Hysteresis

To avoid flapping, the kit waits before going deeper: a device leaves Run for Ready after
a short quiet time, and goes deeper only after a quiet time several times the exit
latency of the next state down ("don't sleep for less time than it costs to wake"). The
quiet times shrink under powersave and on battery, and grow under performance.

### 3.4 Leases and the rest of Atrium

- Moderamen's inhibitor leases (power-and-sleep D1) are activity leases on the display
  and on system sleep.
- Lyra holds a realtime lease on the audio device while a stream plays; Fresco holds an
  interactive lease on GPU and display while anything is animating; Tessera holds a bulk
  lease on NVMe during a commit.
- A background app's leases are background class with a deadline: they never wake a
  device on their own before the deadline (§5.1).
- A lease is revocable like any capability: closing an app, locking a persona or entering
  sleep revokes its leases, and the device can drop.

## 4. Full speed when it matters

### 4.1 Boost

A request under an interactive or realtime lease that finds the device in a deep state
triggers a **boost**: the driver goes straight to Run (not step by step), serves the
request, then follows the normal hysteresis back down. The cost of one fast transition is
small next to the user-visible delay of a slow ramp.

### 4.2 Predictive wake

Many requests are foreseeable. The first event of an interaction tells the system what
is about to be needed, so devices start waking in parallel with the user:

| first event | what starts waking |
|---|---|
| a touch, key or pointer movement on an idle machine | display panel, GPU from GfxOff, the focused app's storage |
| lid open | display, GPU, Wi-Fi, input |
| an app launch from Forum | NVMe to Run, the GPU |
| a network packet for an interactive connection | CPU core out of deep idle, the app's lease holders |
| media play pressed | audio codec and DAC |

Tactus and the power cell send these as hints; a driver treats a hint like a short
interactive lease that expires if no request follows. This is Karythra's TSU prefetch
("prefetch the next task's context") applied to devices.

### 4.3 Adaptive interrupts and polling

| load | mode |
|---|---|
| idle or light | interrupts, with coalescing (§5.2) |
| heavy (the queue never empties for a set time) | the driver cell polls its completion ring within its CPU budget; interrupts off |
| load drops (queue empty for a short time) | back to interrupts |

This is the hybrid Linux NAPI uses for networking, applied to NVMe, network and
high-rate USB. Polling is allowed only within the cell's budget and, outside realtime
classes, only under balanced or performance posture (microkernel §11a.2). Where the CPU
offers low-power waits on memory (arm64 `WFE`/`WFET`, x86 `UMWAIT`), a polling driver
waits that way between bursts.

### 4.4 Dedicated cores under load

For sustained heavy I/O (a large copy, a game streaming assets, high-rate networking) the
power cell may give a driver cell a core of its own for the duration; it is returned when
the lease's throughput class drops.

## 5. Saving power

### 5.1 Batching background work

Background requests carry a deadline. The driver kit holds them until either the device
wakes for another reason (piggyback on the next wake) or the deadline arrives. Mail sync,
index updates, maintenance and backups therefore wake storage and radio
together, once, instead of each on its own schedule. This is the device-level form of the
timer slack in microkernel §11a.2.

### 5.2 Coalescing

- **Interrupt moderation**: completions are delivered after N items or T microseconds,
  with T tied to the tightest active latency tolerance (no moderation under a realtime
  lease).
- **Doorbell suppression**: rings use event indices (as virtio does), so a producer rings
  the doorbell only when the consumer is actually waiting.
- **Write coalescing**: storage writes without a durability request are gathered and
  written in fewer, larger bursts, then the device drops. Tessera's commit is the
  natural batch boundary.

### 5.3 Power domains and the device tree

Devices depend on each other: a PCIe device needs its bridge, a USB device its hub and
controller, an arm64 SoC block its clock, regulator and power domain. The device manager
keeps this tree. **A lease on a child implies a lease on each parent**, with the child's
latency tolerance; when the last child lease goes, the parent may drop. SoC clocks,
regulators and power domains are resources the platform cell manages the same way.

### 5.4 Off really means off

When no lease remains and the hysteresis has run, a device goes as deep as its table
allows, including Off (D3cold, BACO for the GPU, radio off for Wi-Fi and Bluetooth when
nothing is connected). This is safe to do often only because waking is cheap (§6).

## 6. Warm state: making deep sleep cheap to leave

- A driver keeps everything needed to resume as a **sealed object**: loaded firmware,
  device configuration, calibration, the last link-training result, queue layouts. Resume
  from Sleep or Off restores from it instead of re-discovering the device.
- **Resume and restart are one path.** A driver restarted after a crash (microkernel
  §6.4) and a driver resuming from Off both start from the warm state and the current
  epoch. One code path, tested on every resume, so the crash path is never untested.
- IOMMU mappings stay in place across Sleep and Off; there is nothing to remap.

## 7. Coordination with the power cell

- The power cell publishes, on a read-only shared page: posture, energy cap per device
  class, system state (active, idle, locked, dark wake, preparing to sleep) and battery
  state. Drivers read it; they never write it.
- Drivers report demand and residency back through their device-manager endpoint; the
  power cell re-splits the cap on its slow timescale. No driver reacts to another driver's
  output, so the loops cannot oscillate (energy-policy.md).
- **System sleep**: the power cell asks every driver to suspend, in tree order. Each has
  a bounded time; a driver that does not answer is reset and its cell restarted in the
  suspended state, so one bad driver can never stop the machine from sleeping or waking.

## 8. Per-class policy

| class | idle | ready / light | heavy | wake hints |
|---|---|---|---|---|
| **NVMe** | APST to PS3/PS4 by the table | PS1–2 | PS0, polling within budget, own core for long copies | app launch, file-open burst |
| **Wired network** | D3hot with wake-on-LAN when no lease | ASPM L1, interrupt moderation | NAPI-style polling, large rings | incoming packet on an interactive flow |
| **Wi-Fi (Aura)** | radio off when unassociated and no lease; deep power save with long DTIM when idle | power save, beacon-aligned wakeups | power save off under an interactive or streaming lease | lid open, app traffic |
| **GPU** | GfxOff, BACO after longer idle | low clocks | high clocks under a frame or compute lease; posture decides how eagerly | input event, Forum launch |
| **Display** | panel off on lock (power-and-sleep D3) | panel self-refresh, lower refresh rate when static | full refresh rate, VRR under games | input event, lid open |
| **Audio (Lyra)** | codec D3 when no stream | low-power mixing period | realtime lease: no moderation, fixed period | media key, notification |
| **USB (xHCI)** | controller D3 when no devices active | selective suspend per port | full speed for bulk transfers | device plug, HID activity |
| **Input (Tactus)** | devices in low-rate or wake-only mode | normal rate | high rate for games under a game lease | is itself the main source of hints |
| **Bluetooth (Vinculum)** | radio off when nothing paired is near; low-duty scan otherwise | sniff mode for connected devices | active mode for audio | pairing, connect |

## 9. The driver kit

A Rust crate every driver links, so the policy is written once:

```rust
pub trait Device {
    /// The device's states, power and latencies (from hardware or calibration).
    fn power_table(&self) -> &PowerTable;
    /// Move to a state the kit chose. Bounded time; errors mean "reset me".
    async fn enter(&mut self, state: StateId) -> Result<(), DeviceError>;
    /// Save and restore everything resume needs (as a sealed object).
    fn warm_state(&self) -> WarmState;
    async fn restore(&mut self, warm: &WarmState, epoch: Epoch) -> Result<(), DeviceError>;
    /// Serve one batch of ring requests.
    async fn serve(&mut self, batch: RequestBatch) -> Completions;
}
```

The kit owns: leases and their arithmetic, the state choice (§3.2), hysteresis,
boost and wake hints, batching and coalescing, interrupt/polling switching, the
device-tree dependencies, suspend and resume ordering, epochs, energy accounting and the
watchdog on stuck transitions (a transition that overruns its table's latency by a
margin resets the device).

## 10. Accounting and visibility

- The kit records state residency and transitions; energy is residency times the table's
  power, or real counters where the device has them (GPU SMU, battery fuel gauge,
  RAPL for the package).
- Energy is attributed to lease holders in proportion to their leases, so per-app and
  per-persona energy is exact enough to show.
- Curia shows "what is using power" and "what is keeping the machine awake"; the same
  lists are on the command line (cli-parity).

## 11. Gates

Measured against FreeBSD on the same machine (at least 3 runs per arm):

| gate | target |
|---|---|
| idle locked desktop: device-caused wakeups | each attributed to a lease; total within the microkernel §11a.5 budget |
| idle device power (NVMe, NIC, Wi-Fi, GPU, display) | each at its table's deepest allowed state within its hysteresis time |
| first frame after a touch on an idle machine | no slower than FreeBSD with the same drivers |
| NVMe 4K random read latency and sequential throughput | within 10%; polling engaged only under load |
| network throughput and latency under load / when idle | within 10% / no added latency beyond the lease's tolerance |
| audio | no underruns under a realtime lease with everything else at powersave |
| suspend/resume soak | 1000 cycles; a driver that fails is restarted, never hangs the machine |

## 12. Decisions for Shankar

| # | decision | recommendation |
|---|---|---|
| **DR-D1** | Activity leases with latency and throughput as the only way to keep a device awake (§3) | **Yes** |
| **DR-D2** | Common five-level model plus per-device power tables and calibration files (§2) | **Yes** |
| **DR-D3** | Boost, predictive wake from Tactus and the power cell, adaptive interrupt/polling (§4) | **Yes** |
| **DR-D4** | Background requests batched to a deadline, piggybacking on other wakes (§5.1) | **Yes** |
| **DR-D5** | Warm state as a sealed object; resume and restart share one path (§6) | **Yes** |
| **DR-D6** | One shared driver kit owns the policy; drivers implement only state entry, warm state and serving (§9) | **Yes** |
