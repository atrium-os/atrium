# Forma: how Atrium describes a machine

**Status:** direction agreed by Shankar, 2026-12-30; nothing built. It is built with the first arm64 board. The study behind it, with device trees and ACPI compared and counted: [How Atrium should describe a machine](https://claude.ai/artifact/BeXEB4MJifyaZQHQnntrCo). The name (the Roman surveyors' official map of a place) is proposed.

A **forma** says what a machine has that can't be asked for it. A chip has one (`chips/rk3588.forma.toml`) and each board has a short one that uses a chip's (`boards/rock-5b.forma.toml`). PCs have none: the fixed ACPI tables, PCI and USB say it all, and the device manager gets the same list from either.

## Decided

1. **Our own format, not device trees.** A device tree is a source to copy facts from, once, by a tool on the build machine, after which a person reviews the result and ours is the source. No running Atrium reads one.
2. **TOML, data only.** Accepting a file from outside runs none of its code.
3. **Facts only from** files that may be used under MIT or BSD terms, and from hardware manuals; never from those that are GPL only.
4. **A board without a forma is refused** at the start, by name. There is no fallback to its device tree.
5. **Built with the first arm64 board.** Until then two things keep the way open: the device manager's `Description` has room for devices that are on no bus, and the disk driver's logic is apart from how it reaches its device.

## Rules of the format

1. Every field has a type and a unit. A driver declares what its `kind` needs; a field unknown or missing stops the build.
2. `transfers` has to be said of every device: `none`, `guard-unit`, `firewall` or `guard-cell` (the tiers of [the note on devices without an IOMMU](../reviews/2026-12-22-columen-dma-without-iommu.md)). Leaving it out is an error. A device tree says nothing where there is no unit; on the RK3588 that is storage, network and USB.
3. References go by name and may form no circle. The build works out the order.
4. Two devices with the same registers, or one page of registers between two drivers, stop the build. (On the RK3588 65 of 168 register blocks begin in a page with another; on Allwinner's A64 33 of 63.)
5. A board names the devices it uses. What it does not name is not started and gets no power and no access.
6. No old versions: drivers and formae are built and signed together.

Memory size, processors, random seed, the firmware's screen and the board's name come from the firmware at the start and are in no file. Left out as well: start options, tuning for one system's drivers, and whatever a device can be asked.

## Who gets what

The device manager gets registers, interrupts and how transfers are held in; the platform cell clocks, resets, power and pins, which drivers know by name only (`core`); a driver gets its own board values (`bus-width`).

## Open

Add-on boards (a signed forma that a person picks, limited to the pins the board sets aside); how the build's table looks; who is told of a correction in the shared device trees.
