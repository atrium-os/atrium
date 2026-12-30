//! The counts an object keeps of what the whole state says of it: for
//! one object at a time, since each takes a walk of its own.

use columen_abi::{Access, ObjectType};

use super::{add, must, Check, Rule};
use crate::handle::Header;
use crate::kernel::Kernel;
use crate::mem::{Mem, Phys};

/// What is counted along the walk.
#[derive(Default)]
struct Found {
    caps: u32,
    /// Capabilities to frames of the device memory it is.
    frames: u32,
    revokes: u32,
    writers: u32,
    dma_writers: u32,
    runners: u32,
    entries: u32,
    /// Of those, the entries they have in it.
    pages: u32,
    tables: u32,
    devices: u32,
    /// Holds on what was made from it and on itself.
    within: u32,
}

impl<M: Mem> Kernel<M> {
    pub(super) fn sweep_counts(&self, boot: impl Iterator<Item = Phys>, h: Header) -> Check {
        let mem = &self.mem;
        let me = self.stamped(h)?;
        let kind = h.kind(mem)?;
        let untyped = kind == ObjectType::Untyped;
        let mut n = Found::default();
        self.each_object(boot, &mut |o| {
            if untyped && self.within(o, Some(h))? {
                add(&mut n.within, o.holds(mem)?);
            }
            if let Some((up, place)) = self.above(o)? {
                add(&mut n.tables, u32::from(up == h && place.level > 1));
            }
            let domain = o.attached(mem, self.keys)?;
            add(&mut n.devices, u32::from(domain == Some(h)));
            self.each_slot(o, &mut |_, s| {
                let Some(cap) = self.cap(s)? else {
                    return Ok(());
                };
                let mapping = s.mapping(mem)?;
                if let Some(r) = mapping {
                    let there = (r.table, r.table_born) == me;
                    add(&mut n.entries, u32::from(there));
                    if there {
                        add(&mut n.pages, self.pages_of(&cap)?);
                    }
                }
                if cap.object != h {
                    return Ok(());
                }
                add(&mut n.revokes, u32::from(cap.revoking));
                if cap.device.is_some() {
                    add(&mut n.frames, 1);
                    return Ok(());
                }
                add(&mut n.caps, 1);
                // A thread's message buffer is written by the kernel
                // (kernel spec §6.1.3).
                let buffer = cap.kind == ObjectType::Frame && s.holder(mem, self.keys)?.is_some();
                match mapping {
                    Some(r) if r.access == Access::Exec => add(&mut n.runners, 1),
                    Some(r) if r.access == Access::Write && r.dma => add(&mut n.dma_writers, 1),
                    Some(r) if r.access == Access::Write => add(&mut n.writers, 1),
                    _ => add(&mut n.writers, u32::from(buffer)),
                }
                Ok(())
            })
        })?;
        must(
            n.caps == h.caps(mem)?
                && n.revokes == h.revokes(mem)?
                && self.held_by_records(h)? == h.holds(mem)?,
            Rule::Counts,
            h.at(),
        )?;
        let counted = match kind {
            ObjectType::Untyped => {
                self.sweep_clean(h)?;
                n.within == h.held_within(mem)?
                    && (!h.is_device(mem)? || n.frames == h.children(mem)?)
            }
            ObjectType::Frame => {
                n.writers == h.cpu_writers(mem)?
                    && n.dma_writers == h.dma_writers(mem)?
                    && n.runners == h.executors(mem)?
            }
            ObjectType::PageTable => {
                self.sweep_entries(h, n.pages, n.tables)?;
                n.entries == h.entries(mem)? && n.tables == h.tables(mem)?
            }
            ObjectType::DmaDomain => n.devices == h.devices(mem)?,
            _ => true,
        };
        must(counted, Rule::Counts, h.at())
    }
}
