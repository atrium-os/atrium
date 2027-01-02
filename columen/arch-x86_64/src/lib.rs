//! Columen on x86-64: the primitives (hardware layer design, decision
//! H-D1).
//!
//! This is the only crate of the kernel with `unsafe` code. Each
//! `unsafe` block is one instruction or one access to memory, has a
//! `SAFETY:` comment, and a row in `columen/TRUSTED.md`; the check
//! script counts the blocks and compares the number with the ledger.
//! Nothing here decides anything: which value goes into a control
//! register, which address is memory, in which order things happen is
//! all in `columen-hal`, in safe code that runs under test on a host.
//!
//! What the type system cannot say is said once, at [`Core::take`]:
//! whoever calls it promises the machine is in the state the
//! primitives need. Everything else is a safe method on the values
//! made there.
#![no_std]
#![cfg(target_arch = "x86_64")]

use columen_abi::ports::Width;
use columen_hal::ram::Words;
use columen_hal::uart::Ports;
use columen_hal::x86_64::features::control::Registers;
use columen_hal::x86_64::paging::{DEVICES, DIRECT, MOST_DEVICES, MOST_DIRECT, WINDOW};
use core::arch::asm;

#[cfg(feature = "entry")]
pub mod entry;
pub mod lock;
#[cfg(feature = "entry")]
pub mod start;

/// One processor core, in the kernel's hands.
#[derive(Debug)]
pub struct Core {
    /// How many bytes of physical memory the direct map covers.
    direct: u64,
    /// Whether this core reads its time counter by `RDTSCP`: set
    /// where `LFENCE` does not order on it and cannot be made to
    /// ([`Core::order_by_rdtscp`]).
    by_rdtscp: bool,
}

/// The core's I/O ports.
#[derive(Debug)]
pub struct Io(());

/// The word a core claims to stop the machine, and who is told.
///
/// # Safety
/// The kernel's own tables are loaded, or a copy of their upper
/// half: the boot mapped a page of zeros at
/// `columen_hal::x86_64::paging::STOPPING` in them, for writing, which
/// nothing else is ever mapped at or written through.
#[must_use]
pub unsafe fn stopping() -> &'static columen_hal::x86_64::stopping::Stopping {
    let place = core::ptr::with_exposed_provenance::<columen_hal::x86_64::stopping::Stopping>(
        columen_hal::x86_64::paging::STOPPING as usize,
    );
    // SAFETY: by this function's contract the page is mapped and
    // holds what was a valid value when it was all zeros and has
    // been changed only through references made here; every part of
    // it is an atomic, so any number of cores may hold one.
    unsafe { &*place }
}

/// Physical memory through the direct map.
#[derive(Clone, Copy, Debug)]
pub struct Direct {
    bytes: u64,
}

impl Core {
    /// The core this code runs on.
    ///
    /// # Safety
    /// - The caller runs in ring 0 in 64-bit mode with interrupts
    ///   off, on this core, and no other value made here for this
    ///   core is in use.
    /// - The first `direct` bytes of physical memory are mapped
    ///   readable and writable at [`DIRECT`] on, in the tables this
    ///   core has loaded and in every table it will load.
    /// - Every [`Direct`] made from this value is written through
    ///   only by `columen_hal::ram::Ram`, whose set of free memory
    ///   holds nothing the running program is made of: not its
    ///   image, its stacks or its page tables; and by the hardware
    ///   layer's machine (`columen_hal::x86_64::Machine`), which
    ///   writes only into objects of the kernel's that lie in that
    ///   same memory.
    #[must_use]
    pub const unsafe fn take(direct: u64) -> Core {
        Core {
            direct,
            by_rdtscp: false,
        }
    }

    /// How many bytes of physical memory the direct map covers.
    #[must_use]
    pub const fn direct(&self) -> u64 {
        self.direct
    }

    /// The I/O ports.
    #[must_use]
    pub const fn io(&self) -> Io {
        Io(())
    }

    /// The word at a physical address read through the window the
    /// firmware's tables are read in while the kernel boots
    /// (`columen_hal::x86_64::paging::WINDOW`). All ones for an address that
    /// is no multiple of 8 or beyond the window. The caller has
    /// mapped the page there; where nothing is mapped the processor
    /// faults and the kernel stops.
    #[must_use]
    pub fn through_window(&self, at: u64) -> u64 {
        let place = at
            .checked_add(8)
            .filter(|end| at.is_multiple_of(8) && *end <= MOST_DIRECT)
            .and_then(|_| WINDOW.checked_add(at))
            .and_then(|address| usize::try_from(address).ok());
        let Some(place) = place else {
            return u64::MAX;
        };
        let place: *const u64 = core::ptr::with_exposed_provenance(place);
        // SAFETY: `place` is aligned and inside the window, a part of
        // the kernel's half of the address space that holds no Rust
        // object and nothing but read-only pages of the firmware's
        // tables, mapped by the boot for this read. A volatile read:
        // an address with nothing mapped is a fault the kernel stops
        // at, not a value.
        unsafe { place.read_volatile() }
    }

    /// Physical memory.
    #[must_use]
    pub const fn memory(&self) -> Direct {
        Direct { bytes: self.direct }
    }

    /// What the processor says of itself: EAX, EBX, ECX, EDX.
    #[must_use]
    pub fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        let r = core::arch::x86_64::__cpuid_count(leaf, subleaf);
        [r.eax, r.ebx, r.ecx, r.edx]
    }

    /// The top table this core has loaded.
    #[must_use]
    pub fn root(&self) -> u64 {
        let value: u64;
        // SAFETY: reading CR3 changes nothing; ring 0 by the contract
        // of `take`.
        unsafe {
            asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        value & 0x000f_ffff_ffff_f000
    }

    /// Load again the top table that is loaded: every translation
    /// that is not global is forgotten.
    pub fn reload_root(&mut self) {
        let value: u64;
        // SAFETY: reading CR3 changes nothing; ring 0 by the contract
        // of `take`.
        unsafe {
            asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        // SAFETY: the value is the one the processor is running on,
        // so every address that was mapped is mapped as before; the
        // caller has changed entries of that table through `Ram`,
        // which by the contract of `take` holds nothing the running
        // program is made of.
        unsafe {
            asm!("mov cr3, {}", in(reg) value, options(nostack, preserves_flags));
        }
    }

    /// A random number from the processor, if it has one ready.
    pub fn random(&mut self) -> Option<u64> {
        let value: u64;
        let ok: u8;
        // SAFETY: RDRAND writes its two outputs and the flags and
        // nothing else. The caller has checked that the processor
        // has the instruction (`features::missing`), without which
        // the kernel does not get this far.
        unsafe {
            asm!("rdrand {}", "setc {}", out(reg) value, out(reg_byte) ok, options(nomem, nostack));
        }
        (ok != 0).then_some(value)
    }

    /// A number from the processor's entropy source, if it has one
    /// ready.
    pub fn seed(&mut self) -> Option<u64> {
        let value: u64;
        let ok: u8;
        // SAFETY: RDSEED writes its two outputs and the flags and
        // nothing else. The caller has checked that the processor
        // says it has the instruction (`columen_kernel::boot` asks
        // CPUID before each use).
        unsafe {
            asm!("rdseed {}", "setc {}", out(reg) value, out(reg_byte) ok, options(nomem, nostack));
        }
        (ok != 0).then_some(value)
    }

    /// From now on [`Core::time`] reads the counter by `RDTSCP`.
    /// Only after the processor said it has the instruction.
    pub fn order_by_rdtscp(&mut self) {
        self.by_rdtscp = true;
    }

    /// The processor's count of time since it was reset, read in
    /// its place among the instructions around it: the processor
    /// may run `RDTSC` before a load that comes earlier has
    /// finished, or after a store that comes later has begun, and a
    /// reading set beside another processor's, or beside a timer's
    /// count, would then say another moment than the code does
    /// (review finding C-T-15). `LFENCE` before it waits for
    /// everything earlier, and after it holds back everything
    /// later. The compiler is held to the same: it is not told that
    /// the instructions leave memory alone, or it might read the count
    /// before a lock is taken, or a word another core wrote is read.
    #[must_use]
    pub fn time(&self) -> u64 {
        let (low, high): (u32, u32);
        if self.by_rdtscp {
            // SAFETY: RDTSCP reads the counter into two registers
            // and a word the kernel does not use into a third, and
            // touches nothing else; the boot asked CPUID for the
            // instruction before anything set the word that leads
            // here ([`Core::order_by_rdtscp`]).
            unsafe {
                asm!("rdtscp", "lfence", out("eax") low, out("edx") high, out("ecx") _, options(nostack, preserves_flags));
            }
            return u64::from(high) << 32 | u64::from(low);
        }
        // SAFETY: RDTSC reads a counter into two registers and
        // touches nothing else, and LFENCE changes nothing; in ring
        // 0 neither can be refused, and every x86-64 processor has
        // both.
        unsafe {
            asm!("lfence", "rdtsc", "lfence", out("eax") low, out("edx") high, options(nostack, preserves_flags));
        }
        u64::from(high) << 32 | u64::from(low)
    }

    /// Whether this core takes interrupts now: the flag in its flags
    /// register.
    #[must_use]
    pub fn interrupts_on(&self) -> bool {
        self.flags() & (1 << 9) != 0
    }

    /// This core's flags register as it is now.
    #[must_use]
    pub fn flags(&self) -> u64 {
        let flags: u64;
        // SAFETY: the flags are pushed and popped into a register;
        // the stack is as it was afterwards and nothing else is
        // touched.
        unsafe {
            asm!("pushfq", "pop {flags}", flags = out(reg) flags, options(preserves_flags));
        }
        flags
    }

    /// Empty this core's caches, writing back what they hold.
    pub fn flush_caches(&mut self) {
        // SAFETY: WBINVD changes no register and nothing memory
        // holds; ring 0 by the contract of `take`.
        unsafe {
            asm!("wbinvd", options(nostack, preserves_flags));
        }
    }

    /// Stop this core until an interrupt, which with interrupts off
    /// is until it is reset.
    pub fn halt(&mut self) {
        // SAFETY: HLT changes no state; ring 0 by the contract of
        // `take`.
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

impl Registers for Core {
    fn cr0(&self) -> u64 {
        let value: u64;
        // SAFETY: reading CR0 changes nothing; ring 0 by the contract
        // of `take`.
        unsafe {
            asm!("mov {}, cr0", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        value
    }

    fn set_cr0(&mut self, value: u64) {
        // SAFETY: the callers are `features::control::apply`, which
        // keeps protected mode and paging on and turns write
        // protection on, the memory type ranges' writer, which has
        // the caches off meanwhile, and `Core::forbid_extended` with
        // its opposite, which change the one bit for registers the
        // kernel does not use; the running program writes only what its
        // tables map writable, so nothing it does becomes a fault.
        unsafe {
            asm!("mov cr0, {}", in(reg) value, options(nostack, preserves_flags));
        }
    }

    fn cr4(&self) -> u64 {
        let value: u64;
        // SAFETY: reading CR4 changes nothing; ring 0 by the contract
        // of `take`.
        unsafe {
            asm!("mov {}, cr4", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        value
    }

    fn set_cr4(&mut self, value: u64) {
        // SAFETY: the one caller is `features::control::apply`, on a
        // processor that has every feature it turns on (a bit the
        // processor lacks would be a fault here), and it keeps
        // physical address extension on. SMEP and SMAP forbid the
        // kernel what it never does: no user page is mapped yet.
        unsafe {
            asm!("mov cr4, {}", in(reg) value, options(nostack, preserves_flags));
        }
    }

    fn msr(&self, number: u32) -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: RDMSR of a register the processor has changes
        // nothing. The callers name EFER and the page attribute
        // table, which every 64-bit processor has, the supervisor
        // state register, only on a processor that has `XSAVES`,
        // and the in-service registers of the local interrupt
        // controller (`Cpu::read_msr` in `entry.rs`), only after
        // the boot has put the controller in the mode that has its
        // registers there.
        unsafe {
            asm!("rdmsr", in("ecx") number, out("eax") low, out("edx") high,
                 options(nomem, nostack, preserves_flags));
        }
        u64::from(high) << 32 | u64::from(low)
    }

    fn set_msr(&mut self, number: u32, value: u64) {
        let low = (value & 0xffff_ffff) as u32;
        let high = (value >> 32) as u32;
        // SAFETY: the callers are `features::control::apply`, which
        // writes EFER with long mode kept on and adds `SYSCALL` and
        // no-execute, both of which the processor has, and
        // `extended::apply`, which writes zero to the supervisor
        // state register of a processor that has it.
        unsafe {
            asm!("wrmsr", in("ecx") number, in("eax") low, in("edx") high,
                 options(nostack, preserves_flags));
        }
    }
}

impl columen_hal::x86_64::extended::Extended for Core {
    fn extended(&self) -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: XGETBV of register 0 reads XCR0 and changes
        // nothing; `features::control::apply` has turned on the bit
        // of CR4 without which it would fault.
        unsafe {
            asm!("xgetbv", in("ecx") 0u32, out("eax") low, out("edx") high,
                 options(nomem, nostack, preserves_flags));
        }
        u64::from(high) << 32 | u64::from(low)
    }

    fn set_extended(&mut self, mask: u64) {
        let low = (mask & 0xffff_ffff) as u32;
        let high = (mask >> 32) as u32;
        // SAFETY: the one caller is `columen_hal::x86_64::extended::apply`,
        // which writes only components the processor says it can
        // save, x87 and SSE always among them (anything else is a
        // fault here, not a wrong state). The kernel uses none of
        // these registers itself.
        unsafe {
            asm!("xsetbv", in("ecx") 0u32, in("eax") low, in("edx") high,
                 options(nomem, nostack, preserves_flags));
        }
    }
}

// The machine's ports wait for a line's turn as long as the hardware
// layer says and no longer: only a host test may raise the bound.
const _: () = assert!(<Io as Ports>::TURN_LOOKS == 1 << 24);

impl Ports for Io {
    fn read(&mut self, port: u16) -> u8 {
        let byte: u8;
        // SAFETY: IN reads a device's register and no memory. The
        // ports the kernel reads for itself are the serial port's,
        // where reading the line status has no effect on the device;
        // the others are those of [`Io::read_wide`].
        unsafe {
            asm!("in al, dx", in("dx") port, out("al") byte,
                 options(nomem, nostack, preserves_flags));
        }
        byte
    }

    fn write(&mut self, port: u16, byte: u8) {
        // SAFETY: OUT writes a device's register and no memory. The
        // ports the kernel writes for itself are the serial port's
        // and, under an emulator, the port that ends the run; the
        // others are those of [`Io::write_wide`].
        unsafe {
            asm!("out dx, al", in("dx") port, in("al") byte,
                 options(nomem, nostack, preserves_flags));
        }
    }
}

impl Io {
    /// Read the four bytes of a port. For the power management
    /// timer, whose count is read so and changed by no read.
    #[must_use]
    pub fn read_word(&mut self, port: u16) -> u32 {
        let word: u32;
        // SAFETY: IN reads a device's register and no memory; the
        // one port the kernel reads so for itself is a counter's, and
        // the others are those of [`Io::read_wide`].
        unsafe {
            asm!("in eax, dx", in("dx") port, out("eax") word,
                 options(nomem, nostack, preserves_flags));
        }
        word
    }

    /// Read this many bytes at a port a program asked for, through a
    /// capability to it: one the kernel does not keep for itself.
    #[must_use]
    pub fn read_wide(&mut self, port: u16, width: Width) -> u32 {
        match width {
            Width::One => u32::from(Ports::read(self, port)),
            Width::Two => {
                let half: u16;
                // SAFETY: IN reads a device's register and no memory.
                // What that does to the device is the business of
                // whoever has its ports; none is the kernel's.
                unsafe {
                    asm!("in ax, dx", in("dx") port, out("ax") half,
                         options(nomem, nostack, preserves_flags));
                }
                u32::from(half)
            }
            Width::Four => self.read_word(port),
        }
    }

    /// Write them, likewise: the low bytes of `value`.
    pub fn write_wide(&mut self, port: u16, width: Width, value: u32) {
        let [low, second, ..] = value.to_le_bytes();
        match width {
            Width::One => Ports::write(self, port, low),
            Width::Two => {
                let half = u16::from_le_bytes([low, second]);
                // SAFETY: OUT writes a device's register and no
                // memory of its own. A device that is told so to
                // reach memory is behind an IOMMU, and the old DMA
                // controller, which is not, is among the ports the
                // kernel keeps, as is what resets the machine.
                unsafe {
                    asm!("out dx, ax", in("dx") port, in("ax") half,
                         options(nomem, nostack, preserves_flags));
                }
            }
            // SAFETY: as above.
            Width::Four => unsafe {
                asm!("out dx, eax", in("dx") port, in("eax") value,
                     options(nomem, nostack, preserves_flags));
            },
        }
    }

    /// Send the processor with the number `id` at its interrupt
    /// controller the interrupt nothing holds back. It is the word
    /// of a core that stops the machine (`columen_hal::x86_64::stopping`):
    /// the other halts where it is, or, with no stop claimed, stops
    /// the machine itself. Only once this core's interrupt
    /// controller is on (`columen_hal::x86_64::apic::on`); before, the
    /// write is a fault.
    pub fn stop(&mut self, id: u32) {
        let word = columen_hal::x86_64::apic::command::nmi(id);
        let low = (word & 0xffff_ffff) as u32;
        let high = (word >> 32) as u32;
        // SAFETY: the write is a command to the local interrupt
        // controller and changes nothing that memory or a register
        // of this code holds. What it does to the other processor
        // is an entry at its interrupt table's second vector, which
        // every core that is told has loaded (only cores that said
        // they run are told), and that entry halts or stops.
        unsafe {
            asm!("wrmsr", in("ecx") columen_hal::x86_64::apic::msr::COMMAND, in("eax") low, in("edx") high,
                 options(nomem, nostack, preserves_flags));
        }
    }

    /// Stop this core until an interrupt. Whoever has the ports is
    /// the kernel on a core (`Core::take`).
    pub fn halt(&mut self) {
        // SAFETY: HLT changes no state; the ports are had only in
        // ring 0, by the contract of `Core::take`.
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// The registers of devices the kernel drives itself, through the
/// device region (`columen_hal::x86_64::paging::DEVICES`). Used through
/// `columen_hal::devices::Reach` and nothing else: that is what lets
/// through only an address of a register the boot mapped.
///
/// The loader has the same registers at their own addresses, where
/// the firmware maps them ([`Devices::as_the_firmware_maps`]).
#[derive(Clone, Copy, Debug)]
pub struct Devices {
    /// What is added to a physical address.
    base: u64,
}

impl Core {
    /// The way to the registers the boot mapped in the device region.
    ///
    /// # Safety
    /// The value is given to `columen_hal::devices::Reach::new` with
    /// a list of registers, and to nothing else; every range of that
    /// list is mapped, readable and writable, at its own place in
    /// the device region, in the tables this core has loaded and in
    /// every table it will load; and what is there are registers of
    /// devices, no memory: nothing a Rust object lives in.
    #[must_use]
    pub const unsafe fn devices(&self) -> Devices {
        Devices { base: DEVICES }
    }
}

impl Devices {
    /// The way to registers for a program that runs on the
    /// firmware's page tables: each at its own address.
    ///
    /// # Safety
    /// As [`Core::devices`], with "at its own address in the tables
    /// the firmware made, which are loaded" for the place.
    #[must_use]
    pub const unsafe fn as_the_firmware_maps() -> Devices {
        Devices { base: 0 }
    }

    /// The same way as [`Core::devices`] gave the boot, for the
    /// entry code's machine: it exists only once the boot has mapped
    /// the device region and started the units it is given.
    #[cfg(feature = "entry")]
    pub(crate) const fn of_the_boot() -> Devices {
        Devices { base: DEVICES }
    }

    /// Where the register at `offset` of the unit at `unit` is, if
    /// it is one: 8 bytes on a multiple of 8 inside the unit.
    #[cfg(feature = "entry")]
    pub(crate) fn unit_register(unit: u64, offset: u64) -> Option<u64> {
        let inside =
            offset.is_multiple_of(8) && offset.checked_add(8)? <= columen_hal::devices::UNIT_BYTES;
        inside.then(|| unit.checked_add(offset)).flatten()
    }

    /// Where the `bytes` bytes at a physical address are in the
    /// device region; `None` beyond it or off a multiple of `bytes`.
    fn place(&self, at: u64, bytes: u64) -> Option<u64> {
        let end = at.checked_add(bytes)?;
        if !at.is_multiple_of(bytes) || end > MOST_DEVICES {
            return None;
        }
        self.base.checked_add(at)
    }
}

// Every access is one `mov` of exactly the width asked, with the
// accumulator as its register. The width is the device's business: a
// register read wider or narrower than it is means another thing to
// the device. The accumulator is AMD's rule for configuration space
// reached through memory (quirks register, Q-32): the processor
// families that trap such an access to emulate it decode nothing
// else. A compiler may pick any register and any instruction for a
// volatile access, so these are written out.
impl columen_hal::devices::Raw for Devices {
    fn read16(&self, at: u64) -> u16 {
        let Some(place) = self.place(at, 2) else {
            return u16::MAX;
        };
        let value: u16;
        // SAFETY: by the contract of `Core::devices`, `place` is a
        // mapped register of a device; no Rust object is there. A
        // register that is not there after all is a fault the kernel
        // stops at.
        unsafe {
            asm!("mov ax, [{place}]", place = in(reg) place, out("ax") value,
                options(nostack, preserves_flags, readonly));
        }
        value
    }

    fn read32(&self, at: u64) -> u32 {
        let Some(place) = self.place(at, 4) else {
            return u32::MAX;
        };
        let value: u32;
        // SAFETY: as in `read16`.
        unsafe {
            asm!("mov eax, [{place}]", place = in(reg) place, out("eax") value,
                options(nostack, preserves_flags, readonly));
        }
        value
    }

    fn read64(&self, at: u64) -> u64 {
        let Some(place) = self.place(at, 8) else {
            return u64::MAX;
        };
        let value: u64;
        // SAFETY: as in `read16`.
        unsafe {
            asm!("mov rax, [{place}]", place = in(reg) place, out("rax") value,
                options(nostack, preserves_flags, readonly));
        }
        value
    }

    fn write16(&mut self, at: u64, value: u16) {
        let Some(place) = self.place(at, 2) else {
            return;
        };
        // SAFETY: as in `read16`; what the write does is the
        // device's, and the caller's to have decided.
        unsafe {
            asm!("mov [{place}], ax", place = in(reg) place, in("ax") value,
                options(nostack, preserves_flags));
        }
    }

    fn write32(&mut self, at: u64, value: u32) {
        let Some(place) = self.place(at, 4) else {
            return;
        };
        // SAFETY: as in `write16`.
        unsafe {
            asm!("mov [{place}], eax", place = in(reg) place, in("eax") value,
                options(nostack, preserves_flags));
        }
    }

    fn write64(&mut self, at: u64, value: u64) {
        let Some(place) = self.place(at, 8) else {
            return;
        };
        // SAFETY: as in `write16`.
        unsafe {
            asm!("mov [{place}], rax", place = in(reg) place, in("rax") value,
                options(nostack, preserves_flags));
        }
    }
}

impl Direct {
    fn place(&self, at: u64) -> Option<*mut u64> {
        let end = at.checked_add(8)?;
        if !at.is_multiple_of(8) || end > self.bytes {
            return None;
        }
        let address = usize::try_from(DIRECT.checked_add(at)?).ok()?;
        Some(core::ptr::with_exposed_provenance_mut(address))
    }

    /// Move `value` into the `pages` pages of physical memory at
    /// `at`, and have it there for as long as the kernel runs. None,
    /// and nothing written, if it does not fit there or the pages
    /// are not under the direct map.
    ///
    /// # Safety
    /// The pages are memory, and from now on nothing reaches them
    /// but through what is returned, or through what a started core
    /// is handed of it (`start::handed`) once the caller holds it
    /// only to read: the kernel proper was not given them, and no
    /// other value was or will be put there.
    #[must_use]
    pub unsafe fn keep<T>(&self, at: u64, pages: u64, value: T) -> Option<&'static mut T> {
        const PAGE: u64 = 4096;
        let bytes = pages.checked_mul(PAGE)?;
        let fits = u64::try_from(size_of::<T>()).ok()? <= bytes
            && u64::try_from(align_of::<T>()).ok()? <= PAGE;
        if at == 0 || !at.is_multiple_of(PAGE) || !fits || at.checked_add(bytes)? > self.bytes {
            return None;
        }
        let address = usize::try_from(DIRECT.checked_add(at)?).ok()?;
        let to = core::ptr::with_exposed_provenance_mut::<T>(address);
        // SAFETY: the address is a page's, so aligned for `T`; the
        // value fits in pages that are under the direct map, which
        // is mapped writable (`Core::take`), and are nobody else's
        // (this function's contract).
        unsafe { to.write(value) };
        // SAFETY: a `T` was just written there, and by the contract
        // nothing else names the memory, for good.
        unsafe { to.as_mut() }
    }
}

impl Words for Direct {
    type Arch = columen_hal::ram::X86_64;

    /// Nothing: this processor shows its stores in their order, its
    /// instruction caches see them, and a place may be written again
    /// while another core remembers what was there (that core is
    /// asked to forget, and only the program itself can be misled).
    fn order(&mut self, _: columen_hal::ram::Order) {}

    /// A word that is not under the direct map reads as all ones, as
    /// memory that is not there does.
    fn load(&self, at: u64) -> u64 {
        let Some(place) = self.place(at) else {
            return u64::MAX;
        };
        // SAFETY: `place` is aligned and inside the direct map, which
        // by the contract of `take` is mapped readable. A volatile
        // read: what is there may be changed by a device or another
        // core, and is never a Rust object.
        unsafe { place.read_volatile() }
    }

    /// A word that is not under the direct map is not written.
    fn store(&mut self, at: u64, word: u64) {
        let Some(place) = self.place(at) else {
            return;
        };
        // SAFETY: `place` is aligned and inside the direct map, which
        // by the contract of `take` is mapped writable, and the
        // caller is `Ram` or the hardware layer's machine, whose
        // addresses hold nothing the running program is made of: no
        // Rust object lives there.
        unsafe { place.write_volatile(word) }
    }
}

/// Whether the processor is running with five levels of page tables.
/// Only for code in ring 0, which the loader and the kernel are.
#[must_use]
pub fn five_levels() -> bool {
    let value: u64;
    // SAFETY: reading CR4 changes nothing. Outside ring 0 it is a
    // fault and not a wrong answer.
    unsafe {
        asm!("mov {}, cr4", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value & columen_hal::x86_64::features::control::LEVELS_5 != 0
}

/// Leave the loader for the kernel: allow no-execute pages, load the
/// kernel's tables, take its stack, jump to its entry with two
/// arguments. Does not return.
///
/// # Safety
/// - Ring 0, 64-bit mode, four levels of page tables, on a processor
///   that has no-execute pages.
/// - `root` is a top table made by `columen_hal::x86_64::paging` in which
///   the code that is running is mapped at its own address, and
///   `stack` and `entry` are mapped: the kernel's stack top and its
///   entry point.
/// - Nothing of the caller is needed again.
pub unsafe fn enter(root: u64, stack: u64, entry: u64, first: u64, second: u64) -> ! {
    // SAFETY: by the contract above. Interrupts go off first, so
    // nothing of the firmware's runs on the new tables. EFER gets
    // its no-execute bit before the tables that use it are loaded.
    // The stack pointer is left as a call would leave it, 8 below a
    // multiple of 16.
    unsafe {
        asm!(
            "cli",
            "mov ecx, 0xc0000080",
            "rdmsr",
            "or eax, 0x800",
            "wrmsr",
            "mov cr3, r8",
            "mov rsp, r9",
            "sub rsp, 8",
            "xor ebp, ebp",
            "jmp r10",
            in("r8") root,
            in("r9") stack,
            in("r10") entry,
            in("rdi") first,
            in("rsi") second,
            options(noreturn),
        );
    }
}
