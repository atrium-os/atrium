//! The firmware's boot services, as far as this loader uses them: six
//! calls, made through the tables' own function pointers.
//!
//! Only the table layouts come from a crate (`uefi-raw`); the calls
//! are here so that each is one `unsafe` block with its reason and a
//! row in `columen/TRUSTED.md`. What the firmware hands back is
//! checked before it is used: a status, a null pointer, a size.

use core::ffi::c_void;
use uefi_raw::protocol::console::SimpleTextOutputProtocol;
use uefi_raw::protocol::rng::RngProtocol;
use uefi_raw::table::boot::{AllocateType, BootServices, MemoryDescriptor, MemoryType};
use uefi_raw::table::configuration::ConfigurationTable;
use uefi_raw::table::system::SystemTable;
use uefi_raw::{Handle, Status};

/// The most configuration tables looked through for the ACPI root.
const MOST_TABLES: usize = 256;
/// The longest line said on the firmware's console.
const LINE: usize = 160;

type Allocate = unsafe extern "efiapi" fn(AllocateType, MemoryType, usize, *mut u64) -> Status;
type GetMap = unsafe extern "efiapi" fn(
    *mut usize,
    *mut MemoryDescriptor,
    *mut usize,
    *mut usize,
    *mut u32,
) -> Status;
type Locate =
    unsafe extern "efiapi" fn(*const uefi_raw::Guid, *const c_void, *mut *mut c_void) -> Status;
type Exit = unsafe extern "efiapi" fn(Handle, usize) -> Status;

/// A firmware memory map read into this loader's pages.
pub struct Map {
    /// How many descriptors.
    pub entries: u64,
    /// The bytes from one descriptor to the next.
    pub step: u64,
    key: usize,
}

/// The firmware while its boot services last. [`Firmware::leave`]
/// consumes it: nothing can call the firmware afterwards.
pub struct Firmware {
    image: Handle,
    allocate_pages: Allocate,
    get_memory_map: GetMap,
    locate_protocol: Locate,
    exit_boot_services: Exit,
    out: *mut SimpleTextOutputProtocol,
    tables: *const ConfigurationTable,
    table_count: usize,
}

impl Firmware {
    /// The firmware behind the two arguments of a UEFI program's
    /// entry. `None` if the table is not a system table.
    ///
    /// # Safety
    ///
    /// `image` and `table` are the arguments the firmware entered
    /// this program with, boot services have not been left, and this
    /// is called once.
    pub unsafe fn new(image: Handle, table: *const SystemTable) -> Option<Firmware> {
        if table.is_null() {
            return None;
        }
        // SAFETY: by this function's contract `table` is the firmware's
        // system table, readable for as long as boot services last.
        // A copy is taken so that no reference into the firmware's
        // memory is kept.
        let system = unsafe { table.read() };
        if system.header.signature != SystemTable::SIGNATURE || system.boot_services.is_null() {
            return None;
        }
        // SAFETY: the system table's signature was right, so this is
        // its pointer to the boot services table, not null (checked)
        // and valid until boot services are left. A copy, as above.
        let boot: BootServices = unsafe { system.boot_services.read() };
        Some(Firmware {
            image,
            allocate_pages: boot.allocate_pages,
            get_memory_map: boot.get_memory_map,
            locate_protocol: boot.locate_protocol,
            exit_boot_services: boot.exit_boot_services,
            out: system.stdout,
            tables: system.configuration_table,
            table_count: system.number_of_configuration_table_entries,
        })
    }

    /// `count` pages of loader data, at their own address. Not zeroed.
    pub fn pages(&self, count: usize) -> Option<u64> {
        let mut at = 0u64;
        // SAFETY: AllocatePages with a place for the address it
        // gives; boot services last (`self` exists).
        let status = unsafe {
            (self.allocate_pages)(
                AllocateType::ANY_PAGES,
                MemoryType::LOADER_DATA,
                count,
                &mut at,
            )
        };
        (status.is_success() && at != 0 && at.is_multiple_of(4096)).then_some(at)
    }

    /// Say one line on the firmware's console, if it has one. Only
    /// ASCII is said; anything else becomes a question mark.
    pub fn say(&self, text: &str) {
        if self.out.is_null() {
            return;
        }
        let mut line = [0u16; LINE];
        // Room is kept for the line's end and the closing zero.
        let most = LINE.saturating_sub(3);
        let mut used = 0usize;
        for (slot, byte) in line.iter_mut().zip(text.bytes().take(most)) {
            *slot = if byte.is_ascii() && !byte.is_ascii_control() {
                u16::from(byte)
            } else {
                u16::from(b'?')
            };
            used = used.saturating_add(1);
        }
        for (slot, unit) in line.iter_mut().skip(used).zip([13u16, 10]) {
            *slot = unit;
        }
        // SAFETY: `out` is the system table's console output protocol,
        // not null (checked) and valid while boot services last; only
        // the function pointer is read.
        let output = unsafe { (*self.out).output_string };
        // SAFETY: OutputString with the protocol itself and a string
        // that ends in a zero inside `line` (its last unit is never
        // written).
        let _ = unsafe { output(self.out, line.as_ptr()) };
    }

    /// The address of the ACPI 2 root pointer, from the configuration
    /// tables.
    pub fn acpi_root(&self) -> Option<u64> {
        if self.tables.is_null() {
            return None;
        }
        for i in 0..self.table_count.min(MOST_TABLES) {
            let place = self.tables.wrapping_add(i);
            // SAFETY: the system table says `table_count` entries
            // stand at `tables` (not null, checked); `i` is below
            // that. A copy of one entry.
            let entry = unsafe { place.read() };
            if entry.vendor_guid == ConfigurationTable::ACPI2_GUID {
                return u64::try_from(entry.vendor_table.addr()).ok();
            }
        }
        None
    }

    /// Fill `bytes` from the firmware's random number protocol, if it
    /// has one.
    pub fn random(&self, bytes: &mut [u8]) -> Option<()> {
        let mut found: *mut c_void = core::ptr::null_mut();
        // SAFETY: LocateProtocol with the protocol's identifier and a
        // place for the pointer; boot services last.
        let status =
            unsafe { (self.locate_protocol)(&RngProtocol::GUID, core::ptr::null(), &mut found) };
        if !status.is_success() || found.is_null() {
            return None;
        }
        let rng: *mut RngProtocol = found.cast();
        // SAFETY: the firmware has just given this pointer as its
        // random number protocol, not null (checked); only the
        // function pointer is read.
        let get = unsafe { (*rng).get_rng };
        // SAFETY: GetRNG with the protocol itself, the default
        // algorithm, and a buffer of exactly the length passed.
        let status = unsafe { get(rng, core::ptr::null(), bytes.len(), bytes.as_mut_ptr()) };
        status.is_success().then_some(())
    }

    /// Read the memory map into `bytes` bytes at `at`, which are this
    /// loader's pages. `None` if it does not fit or its descriptors
    /// are not of whole words.
    pub fn map(&self, at: u64, bytes: u64) -> Option<Map> {
        let mut size = usize::try_from(bytes).ok()?;
        let mut key = 0usize;
        let mut step = 0usize;
        let mut version = 0u32;
        let buffer: *mut MemoryDescriptor =
            core::ptr::with_exposed_provenance_mut(usize::try_from(at).ok()?);
        // SAFETY: GetMemoryMap with a buffer of `size` bytes that the
        // caller owns (pages from `pages`) and places for what it
        // gives back; the firmware writes at most `size` bytes.
        let status =
            unsafe { (self.get_memory_map)(&mut size, buffer, &mut key, &mut step, &mut version) };
        let step = u64::try_from(step).ok()?;
        let size = u64::try_from(size).ok()?;
        // A descriptor is five words at least, and is read word by word.
        if !status.is_success() || step < 40 || !step.is_multiple_of(8) || size > bytes {
            return None;
        }
        Some(Map {
            entries: size / step,
            step,
            key,
        })
    }

    /// Leave boot services with the map just read. On refusal the
    /// firmware is given back: the map was stale, and only
    /// [`Firmware::map`] and this may be called again.
    pub fn leave(self, map: &Map) -> Result<(), Firmware> {
        // SAFETY: ExitBootServices with this image's handle and the
        // key of the newest memory map. The caller uses no boot
        // service afterwards: `self` is consumed on success.
        let status = unsafe { (self.exit_boot_services)(self.image, map.key) };
        if status.is_success() {
            Ok(())
        } else {
            Err(self)
        }
    }
}

/// The status of a loader that could not start the kernel.
pub const FAILED: Status = Status::LOAD_ERROR;
