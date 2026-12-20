//! DMA domains (kernel spec §3.2, §3.6): what a device may reach.
//!
//! A DMA domain is an address space for a device: tables installed in
//! it with `MapTable`, frames mapped in it with `Map`, the same calls
//! and the same counts. Three things differ. Its tables are in the
//! IOMMU's format (`pte.rs`). A device's write counts against sealing
//! and execution like a processor's, in a count of its own. And nobody
//! makes a domain from memory alone: which device a domain stands in
//! front of is the root task's to decide, so making one needs the
//! IommuControl capability.

use crate::kernel::{has, Kernel, SlotName, Stop};
use crate::mem::Mem;
use columen_abi::{Error, ObjectType, Rights};

impl<M: Mem> Kernel<M> {
    /// Make a DMA domain from the untyped memory named by the
    /// capability in `untyped`, in the empty slot `dst`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` and `NoRights` (needs
    /// the write right) for `control`; then as `retype`.
    pub fn make_dma_domain(
        &mut self,
        untyped: SlotName,
        control: SlotName,
        dst: SlotName,
    ) -> Result<(), Stop> {
        let cs = self.validate(control)?;
        let ccap = self
            .cap(cs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if ccap.kind != ObjectType::IommuControl {
            return Err(Error::WrongKind.into());
        }
        if !has(ccap.rights, Rights::WRITE) {
            return Err(Error::NoRights.into());
        }
        self.make(untyped, ObjectType::DmaDomain, 0, &[dst])
    }
}
