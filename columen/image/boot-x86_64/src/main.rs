//! Columen's UEFI loader for x86-64 (hardware layer design §4).
//!
//! It puts the kernel's image into memory as `columen_hal::elf` reads
//! it, builds the kernel's page tables with `columen_hal::paging`,
//! copies the firmware's memory map as the firmware gave it, finds
//! the ACPI root pointer and asks the firmware for random bytes,
//! leaves boot services and jumps. It decides nothing: what is free,
//! what the kernel takes and what the processor is set to are the
//! kernel's to say.
//!
//! Everything it allocates is the firmware's "loader data", which
//! the kernel never counts as free: the image, the tables and the
//! stack stay where they are for as long as the kernel runs.
//!
//! One thing it does to the machine: it takes from every PCI
//! function the right to start transfers, as its last act before it
//! leaves the firmware and again right after (hardware layer design
//! §5e, H5-2). Until the kernel has its IOMMUs on, that is what
//! holds a device back; the kernel looks at every function again and
//! does not boot with one that kept the right.
//!
//! The `unsafe` here is of six kinds, each a row in
//! `columen/TRUSTED.md`: the firmware's calls (all in `firmware`),
//! words written to pages this loader was just given, the firmware's
//! tables read where they are, the way to configuration space, the
//! entry's name, and the jump.
#![no_std]
#![no_main]

mod firmware;

use columen_hal::acpi::{self, ConfigSpaces, Iommus};
use columen_hal::devices::{Driven, Reach};
use columen_hal::elf::Image;
use columen_hal::features;
use columen_hal::handover::{entry_words, Handover, ENTRY_WORDS, MAX_ENTRIES, WORDS};
use columen_hal::memory::{Free, Region};
use columen_hal::paging::{self, Pages, HUGE, PAGE, STACK_TOP};
use columen_hal::pci;
use columen_hal::uart;
use core::fmt::Write;
use firmware::Firmware;
use uefi_raw::table::boot::MemoryType;
use uefi_raw::table::system::SystemTable;
use uefi_raw::{Handle, Status};

/// The kernel's image, built just before this loader.
static KERNEL: &[u8] = include_bytes!(env!("COLUMEN_KERNEL"));
/// The SHA-256 of those bytes, as the build script found them.
static KERNEL_SUM: &str = env!("COLUMEN_KERNEL_SHA256");
/// The first program's file, built just before the kernel: the
/// kernel builds the first cell from it.
static ROOT: &[u8] = include_bytes!(env!("COLUMEN_ROOT"));
/// The SHA-256 of those bytes.
static ROOT_SUM: &str = env!("COLUMEN_ROOT_SHA256");

/// How many pages the boot core's stack has. More than a core has
/// once the kernel runs: the boot has large tables on its stack. The
/// image's build adds up what the boot's own functions take and
/// refuses more than half of this (`scripts/columen-frames.py`, which
/// reads this line).
const STACK_PAGES: u64 = 128;
/// The least the direct map covers: the first 4 GiB, where the
/// firmware's tables and the kernel's device registers are.
const LEAST_DIRECT: u64 = 4 * HUGE;

/// The bytes kept for the firmware's memory map: room for the most
/// entries the kernel reads, at the largest descriptor expected.
const MAP_BYTES: u64 = MAX_ENTRIES * 64;
/// How many entries fewer than the most the map must have before the
/// firmware is left: the last allocations and the leaving itself can
/// split a few ranges, and nothing can be said afterwards.
const MAP_SLACK: u64 = 64;

/// Pages from the firmware, all zero, as loader data.
fn pages(firmware: &Firmware, count: u64) -> Option<u64> {
    let count = usize::try_from(count).ok()?;
    let at = firmware.pages(count)?;
    let bytes = count.checked_mul(4096)?;
    let place: *mut u8 = core::ptr::with_exposed_provenance_mut(usize::try_from(at).ok()?);
    // SAFETY: the firmware has just given this loader `count` whole
    // pages at `at`, mapped at their own address and nobody else's.
    unsafe { place.write_bytes(0, bytes) };
    Some(at)
}

/// Memory at its own address, as the firmware maps all of it: the
/// tables are built in pages from [`pages`].
struct Tables<'a>(&'a Firmware);

impl Pages for Tables<'_> {
    fn page(&mut self) -> Option<u64> {
        pages(self.0, 1)
    }
    fn load(&self, at: u64) -> Option<u64> {
        get(at)
    }
    fn store(&mut self, at: u64, word: u64) -> Option<()> {
        put(at, word);
        Some(())
    }
}

/// Read a word of a page this loader allocated.
fn get(at: u64) -> Option<u64> {
    let place: *const u64 = core::ptr::with_exposed_provenance(usize::try_from(at).ok()?);
    // SAFETY: every caller passes the address of an aligned word
    // inside pages got from `pages`, which are this loader's, mapped
    // at their own address: `paging` reads only its tables, and the
    // memory map is read inside the bytes the firmware filled.
    Some(unsafe { place.read() })
}

/// Write a word into a page this loader allocated.
fn put(at: u64, word: u64) {
    let Ok(address) = usize::try_from(at) else {
        return;
    };
    let place: *mut u64 = core::ptr::with_exposed_provenance_mut(address);
    // SAFETY: every caller passes the address of an aligned word
    // inside pages got from `pages`, which are this loader's alone.
    unsafe { place.write(word) };
}

/// The vector a loader for the pin test gives the pins of PCI devices.
#[cfg(feature = "pins")]
const PIN_VECTOR: u32 = 0x56;

/// For the smoke test of a pin interrupt (hardware layer design
/// H5-9): the pins PCI devices interrupt by (16 to 23 of the
/// emulator's one I/O interrupt controller, at its usual address)
/// are unmasked, each to the first processor with [`PIN_VECTOR`], on
/// an edge. The kernel never does this: it uses no pin. A device that
/// raises its pin then has its interrupt sent, and what the test
/// looks for is the IOMMU refusing it, as the controller's own entry
/// in the device table says.
#[cfg(feature = "pins")]
fn open_pins() {
    const INDEX: usize = 0xfec0_0000;
    const DATA: usize = 0xfec0_0010;
    let index: *mut u32 = core::ptr::with_exposed_provenance_mut(INDEX);
    let data: *mut u32 = core::ptr::with_exposed_provenance_mut(DATA);
    for pin in 16u32..24 {
        for (register, word) in [(0x11 + 2 * pin, 0), (0x10 + 2 * pin, PIN_VECTOR)] {
            // SAFETY: the two registers of the emulated machine's I/O
            // interrupt controller, which the firmware's tables map
            // one to one and nothing else uses now that the firmware
            // is left; a loader with this feature runs on that machine only.
            unsafe {
                index.write_volatile(register);
                data.write_volatile(word);
            }
        }
    }
}

/// Copy bytes into a page this loader allocated.
fn copy(to: u64, from: &[u8]) {
    let Ok(address) = usize::try_from(to) else {
        return;
    };
    let place: *mut u8 = core::ptr::with_exposed_provenance_mut(address);
    // SAFETY: each caller copies bytes into the pages it allocated
    // for them, which are at least as long.
    unsafe { place.copy_from_nonoverlapping(from.as_ptr(), from.len()) };
}

/// The firmware's tables where they are: the firmware maps every
/// address at itself.
struct Itself;

impl acpi::Bytes for Itself {
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
        let no = acpi::Error::NotMemory(at);
        let address = usize::try_from(at).map_err(|_| no)?;
        if address == 0 || address.checked_add(into.len()).is_none() {
            return Err(no);
        }
        let place: *const u8 = core::ptr::with_exposed_provenance(address);
        // SAFETY: the address is the firmware's ACPI root pointer or
        // one a table of the firmware's leads to, inside the length
        // that table gives of itself, which the reader has bounded;
        // boot services are not left yet or their map is still
        // loaded, and it maps the firmware's tables to be read. The
        // bytes are copied out: nothing here keeps a reference.
        unsafe { place.copy_to_nonoverlapping(into.as_mut_ptr(), into.len()) };
        Ok(())
    }
}

/// Configuration space as the firmware's tables name it, and the
/// IOMMUs if they name any. Without an IOMMU the walk is the same:
/// an image for a machine that has none starts from the state the
/// real one starts from, and a fault of the walk shows in both.
fn devices(acpi_root: u64) -> Option<(ConfigSpaces, Option<Iommus>)> {
    let root = acpi::Root::find(&Itself, acpi_root).ok()?;
    let spaces = root.table(&Itself, b"MCFG").ok()??;
    let iommus = match root.table(&Itself, b"IVRS") {
        Ok(Some(iommus)) => Some(Iommus::read(&Itself, &iommus).ok()?),
        Ok(None) => None,
        Err(_) => return None,
    };
    Some((ConfigSpaces::read(&Itself, &spaces).ok()?, iommus))
}

/// Take from every function the right to start transfers, bridges
/// included, the IOMMUs' own functions left alone, and read each
/// back.
fn quiet((spaces, iommus): &(ConfigSpaces, Option<Iommus>)) -> pci::Quieted {
    let driven = Driven::of(Some(spaces), iommus.as_ref());
    // SAFETY: the value goes to `Reach::new` with that list and to
    // nothing else, and `Reach` lets through configuration space as
    // the firmware's own table places it and no other address; the
    // firmware's page tables are loaded and map it at its own
    // address, as they map all the firmware itself reaches; nothing
    // there is memory.
    let raw = unsafe { columen_arch_x86_64::Devices::as_the_firmware_maps() };
    pci::quiet(&mut Reach::new(raw, driven), spaces, iommus.as_ref())
}

/// One line of text on the stack.
struct Line {
    bytes: [u8; 160],
    used: usize,
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for byte in text.bytes() {
            // A line too long is cut, not refused.
            if let Some(slot) = self.bytes.get_mut(self.used) {
                *slot = byte;
                self.used = self.used.saturating_add(1);
            }
        }
        Ok(())
    }
}

fn say(firmware: &Firmware, text: core::fmt::Arguments<'_>) {
    let mut line = Line {
        bytes: [0; 160],
        used: 0,
    };
    let _ = line.write_fmt(text);
    let said = line.bytes.get(..line.used).unwrap_or(&[]);
    firmware.say(core::str::from_utf8(said).unwrap_or("?"));
}

/// One descriptor of a firmware memory map in this loader's pages.
fn described(map: u64, step: u64, n: u64) -> Option<Region> {
    let at = map.checked_add(n.checked_mul(step)?)?;
    // The kind is the descriptor's first 32 bits.
    let kind = u32::try_from(get(at)? & 0xffff_ffff).ok()?;
    // What holds ACPI's tables (kinds 9 and 10), called reserved.
    #[cfg(feature = "smoke-window")]
    let kind = if matches!(kind, 9 | 10) {
        columen_hal::memory::RESERVED
    } else {
        kind
    };
    Some(Region {
        base: get(at.checked_add(8)?)?,
        bytes: get(at.checked_add(24)?)?.saturating_mul(4096),
        kind,
        attributes: get(at.checked_add(32)?)?,
    })
}

/// What is ready when boot services are left.
struct Ready {
    root: u64,
    entry: u64,
    handover: u64,
    map: u64,
    direct: u64,
    acpi_root: u64,
    seeds: Option<[u64; 8]>,
    /// Where the first program's file is, and how many bytes.
    task: u64,
    task_bytes: u64,
    /// Configuration space, if the tables name it, and the IOMMUs.
    devices: Option<(ConfigSpaces, Option<Iommus>)>,
}

fn prepare(firmware: &Firmware) -> Result<Ready, &'static str> {
    #[cfg(feature = "smoke-window")]
    say(
        firmware,
        format_args!("columen-boot: SMOKE: the memory of ACPI's tables is called reserved"),
    );
    let missing = features::missing(|leaf, subleaf| {
        let r = core::arch::x86_64::__cpuid_count(leaf, subleaf);
        [r.eax, r.ebx, r.ecx, r.edx]
    });
    #[cfg(feature = "smoke")]
    let missing = missing.without(&features::SMOKE_WAIVED);
    if !missing.none() {
        for f in missing.iter() {
            say(
                firmware,
                format_args!("columen-boot: processor lacks {}", f.name()),
            );
        }
        return Err("the processor lacks what the kernel needs");
    }
    if columen_arch_x86_64::five_levels() {
        return Err("the firmware runs with five levels of page tables");
    }
    let image = Image::read(KERNEL).map_err(|_| "the kernel's image is not one")?;

    // Room for the memory map, used now and again at the end: nothing
    // can be allocated once the final map is read.
    let map = pages(firmware, MAP_BYTES.div_ceil(PAGE)).ok_or("no room for the memory map")?;

    // How far memory goes: the direct map covers all of it.
    let now = firmware.map(map, MAP_BYTES).ok_or("no memory map")?;
    if now.entries.saturating_add(MAP_SLACK) > MAX_ENTRIES {
        return Err("the memory map has more entries than the kernel reads");
    }
    // Only what the map calls memory is mapped, never a device's
    // registers: ranges that touch are one, and each is mapped in
    // the largest pages that fit inside it. The kernel checks the
    // result against the map it is handed.
    let mapped = Free::mapped((0..now.entries).filter_map(|n| described(map, now.step, n)))
        .map_err(|_| "the memory map cannot be used")?;
    let top = mapped
        .ranges()
        .fold(LEAST_DIRECT, |top, (_, end)| top.max(end));
    let direct = top.saturating_add(HUGE - 1) / HUGE * HUGE;

    let mut tables = Tables(firmware);
    let no_tables = |_| "no room for the page tables";
    let root = paging::new_root(&mut tables).map_err(no_tables)?;
    for (base, end) in mapped.ranges() {
        paging::map_direct(&mut tables, root, base, end).map_err(no_tables)?;
        paging::map_low(&mut tables, root, base, end).map_err(no_tables)?;
    }
    for s in image.segments() {
        let at = pages(firmware, s.pages()).ok_or("no room for the kernel's image")?;
        let end = s.offset.saturating_add(s.filled);
        copy(
            at,
            KERNEL
                .get(s.offset..end)
                .ok_or("the kernel's image is cut short")?,
        );
        for n in 0..s.pages() {
            let offset = n * PAGE;
            paging::map_page(&mut tables, root, s.at + offset, at + offset, s.to)
                .map_err(no_tables)?;
        }
    }
    let stack = pages(firmware, STACK_PAGES).ok_or("no room for the kernel's stack")?;
    for n in 0..STACK_PAGES {
        let offset = n * PAGE;
        paging::map_page(
            &mut tables,
            root,
            STACK_TOP - STACK_PAGES * PAGE + offset,
            stack + offset,
            paging::Use::Write,
        )
        .map_err(no_tables)?;
    }
    // The first program's file goes as it is, in whole pages of its
    // own: the kernel reads it there.
    let task_bytes = ROOT.len() as u64;
    let task =
        pages(firmware, task_bytes.div_ceil(PAGE).max(1)).ok_or("no room for the first program")?;
    copy(task, ROOT);
    let handover = pages(firmware, 1).ok_or("no room for the hand-over")?;
    let acpi_root = firmware
        .acpi_root()
        .ok_or("the firmware has no ACPI 2 tables")?;

    // Random bytes, if the firmware has them.
    let mut bytes = [0u8; 64];
    let seeds = firmware.random(&mut bytes).and_then(|()| {
        let mut words = [0u64; 8];
        for (word, chunk) in words.iter_mut().zip(bytes.chunks_exact(8)) {
            *word = u64::from_le_bytes(<[u8; 8]>::try_from(chunk).ok()?);
        }
        Some(words)
    });
    if seeds.is_none() {
        say(
            firmware,
            format_args!("columen-boot: the firmware gives no random bytes"),
        );
    }
    Ok(Ready {
        root,
        entry: image.entry,
        handover,
        map,
        direct,
        acpi_root,
        seeds,
        task,
        task_bytes,
        devices: devices(acpi_root),
    })
}

/// Read the newest memory map and leave the firmware with it; again
/// if the firmware says the map was stale, three times at most.
/// Between the reading and the leaving nothing else is asked of the
/// firmware, and after a refusal nothing but these two calls: no
/// line is said and nothing allocated, since either changes the map
/// and UEFI allows neither once leaving has been tried.
fn leave(mut firmware: Firmware, map: u64) -> Option<firmware::Map> {
    for _ in 0..3 {
        let now = firmware.map(map, MAP_BYTES)?;
        match firmware.leave(&now) {
            Ok(()) => return Some(now),
            Err(back) => firmware = back,
        }
    }
    None
}

/// The firmware enters here.
// SAFETY: the name is the one the UEFI target's linker takes as the
// program's entry; no other symbol has it.
#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, table: *const SystemTable) -> Status {
    // SAFETY: these are the entry's own arguments, boot services
    // last, and this is the only call.
    let Some(firmware) = (unsafe { Firmware::new(image, table) }) else {
        return firmware::FAILED;
    };
    say(
        &firmware,
        format_args!("columen-boot: loading the kernel, sha256 {KERNEL_SUM}"),
    );
    say(
        &firmware,
        format_args!("columen-boot: carrying the first program, sha256 {ROOT_SUM}"),
    );
    let ready = match prepare(&firmware) {
        Ok(ready) => ready,
        Err(why) => {
            say(&firmware, format_args!("columen-boot: STOP {why}"));
            return firmware::FAILED;
        }
    };
    // The last act before leaving: from here until the kernel has
    // its IOMMUs on, no device may start a transfer. The firmware is
    // asked for nothing but its memory map after this, and its own
    // drivers are told to stop when it is left.
    if let Some(devices) = &ready.devices {
        let quieted = quiet(devices);
        say(
            &firmware,
            format_args!(
                "columen-boot: bus mastering taken from {} of {} functions",
                quieted.cleared, quieted.functions
            ),
        );
        if let Some((segment, number)) = quieted.deaf {
            say(
                &firmware,
                format_args!(
                    "columen-boot: STOP function {number:#x} of segment {segment} keeps bus mastering"
                ),
            );
            return firmware::FAILED;
        }
    }
    say(
        &firmware,
        format_args!("columen-boot: leaving the firmware"),
    );
    let Some(map) = leave(firmware, ready.map) else {
        // Nothing may be said: the firmware's console is a boot
        // service and the map it was asked about is stale.
        return firmware::FAILED;
    };
    // Again, for what the firmware's drivers switched back on while
    // they were told to stop. The firmware's console went with the
    // firmware: this is said on the port the kernel speaks on next.
    // A function that keeps the bit is the kernel's to stop for,
    // which looks at every one before it touches an IOMMU.
    if let Some(devices) = &ready.devices {
        let quieted = quiet(devices);
        // SAFETY: of the value only the I/O ports are used, which
        // need no map; boot services are left, so no driver of the
        // firmware writes to the port between these bytes.
        let io = unsafe { columen_arch_x86_64::Core::take(0) }.io();
        let mut serial = uart::Serial::start(io, uart::COM1);
        let _ = writeln!(
            serial,
            "columen-boot: after the firmware, bus mastering taken from {} more of {} functions",
            quieted.cleared, quieted.functions
        );
    }
    #[cfg(feature = "pins")]
    open_pins();
    // The firmware's descriptors become the hand-over's entries in
    // place. An entry is four words and a descriptor at least five
    // (`Firmware::map` refuses less), so entry n ends before
    // descriptor n + 1 begins and overwrites only descriptors
    // already read.
    let entries = map.entries.min(MAX_ENTRIES);
    for n in 0..entries {
        let region = described(ready.map, map.step, n).unwrap_or(Region {
            base: 0,
            bytes: 0,
            kind: MemoryType::UNUSABLE.0,
            attributes: 0,
        });
        for (i, word) in entry_words(&region).into_iter().enumerate() {
            put(ready.map + (n * ENTRY_WORDS + i as u64) * 8, word);
        }
    }
    let seeds = ready.seeds.unwrap_or([0; 8]);
    let handover = Handover {
        map: ready.map,
        entries,
        acpi_root: ready.acpi_root,
        root_table: ready.root,
        direct: ready.direct,
        kernel_seed: [seeds[0], seeds[1], seeds[2], seeds[3]],
        task_seed: [seeds[4], seeds[5], seeds[6], seeds[7]],
        seeded: ready.seeds.is_some(),
        task: ready.task,
        task_bytes: ready.task_bytes,
    };
    let words: [u64; WORDS] = handover.words();
    for (i, word) in words.into_iter().enumerate() {
        put(ready.handover + i as u64 * 8, word);
    }
    // SAFETY: ring 0 in 64-bit mode with four levels of tables on a
    // processor with no-execute pages (both checked in `prepare`);
    // `root` was made by `paging` with this loader's memory mapped at
    // its own address (`map_low`), the kernel's stack below
    // `STACK_TOP` and its image, in which `entry` lies (`Image::read`
    // checked that); nothing here is used again.
    unsafe {
        columen_arch_x86_64::enter(
            ready.root,
            STACK_TOP,
            ready.entry,
            ready.handover,
            ready.direct,
        )
    }
}

/// Nothing can be said after boot services are left, and before that
/// every failure is a message and a status; what remains is a failed
/// check of a debug build.
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
