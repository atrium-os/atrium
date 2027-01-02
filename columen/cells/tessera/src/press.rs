//! Where manifests are made (docs/spec/tessera-fs.md §6).

use crate::packs::MOST_MANIFEST;
use columen_files::Wrong;
use tessera_decode::codec::{off, MAGIC_MANIFEST, MANIFEST_HEADER_SIZE};

/// One manifest that is being made.
pub struct Press {
    bytes: [u8; MOST_MANIFEST],
    length: usize,
    count: u32,
}

impl Press {
    /// With nothing in it.
    pub const NONE: Press = Press {
        bytes: [0; MOST_MANIFEST],
        length: 0,
        count: 0,
    };

    /// Begin one of this kind.
    pub fn begins(&mut self, kind: u8) {
        self.length = MANIFEST_HEADER_SIZE;
        self.count = 0;
        if let Some(head) = self.bytes.get_mut(..MANIFEST_HEADER_SIZE) {
            head.fill(0);
        }
        self.says(0, MAGIC_MANIFEST);
        self.says(4, &1u16.to_le_bytes());
        self.says(off::MH_KIND, &[kind]);
    }

    /// Put this into its head.
    fn says(&mut self, at: usize, what: &[u8]) {
        let to = self.bytes.get_mut(at..at.saturating_add(what.len()));
        if let Some(to) = to {
            to.copy_from_slice(what);
        }
    }

    /// Put this behind what it has.
    ///
    /// # Errors
    /// [`Wrong::NoRoom`] if that is more than a manifest may have.
    pub fn puts(&mut self, what: &[u8]) -> Result<(), Wrong> {
        let end = self.length.saturating_add(what.len());
        let to = self.bytes.get_mut(self.length..end).ok_or(Wrong::NoRoom)?;
        to.copy_from_slice(what);
        self.length = end;
        Ok(())
    }

    /// It has one entry more, of what was put.
    pub fn counts(&mut self, entries: u32) {
        self.count = self.count.saturating_add(entries);
    }

    /// How many entries it has.
    #[must_use]
    pub const fn count(&self) -> u32 {
        self.count
    }

    /// It is done. What it is of has so many bytes.
    pub fn ends(&mut self, size: u64) {
        self.says(off::MH_LOGICAL_SIZE, &size.to_le_bytes());
        self.says(off::MH_ENTRY_COUNT, &self.count.to_le_bytes());
    }

    /// All of it.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }

    /// What is behind its head.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        self.bytes().get(MANIFEST_HEADER_SIZE..).unwrap_or(&[])
    }
}
