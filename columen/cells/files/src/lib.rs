//! Files, for any file system (docs/spec/columen-store.md): the calls
//! about them, the service that keeps clients apart, the reading of a disk
//! that is not trusted, and a client's side. A file system is a
//! [`Volume`], and is asked for nothing else.
#![cfg_attr(not(test), no_std)]

pub mod blocks;
pub mod calls;
pub mod client;
pub mod names;
pub mod service;
pub mod words;

/// Why something can't be had.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wrong {
    /// There is no such name.
    Nothing,
    /// It is not of the kind for that.
    NotThat,
    /// The disk has something that no file system leaves there.
    Damaged(Damage),
    /// The disk could not read it.
    Failed,
    /// It took more than it may.
    TooMuch,
    /// There is no room on the disk for that.
    NoRoom,
    /// It can't be changed here, and why.
    ReadOnly(Damage),
    /// The disk could not do it, and nobody knows whether the change is on
    /// it.
    Unsure(Damage),
    /// There is something of that name already.
    There,
    /// The file is not what it was when the draft of it began.
    Changed,
    /// The directory has names in it.
    NotEmpty,
    /// What has to be done before the first change is not done yet, but
    /// goes on with every call.
    Later,
}

/// What is damaged, for the log.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Damage {
    /// What it is.
    pub what: &'static str,
    /// Where: the file system's own number for it.
    pub at: u64,
}

/// This, as what is wrong.
#[must_use]
pub const fn damaged(what: &'static str, at: u64) -> Wrong {
    Wrong::Damaged(Damage { what, at })
}

/// What something in a file system is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// It has bytes.
    File,
    /// It has names.
    Directory,
    /// Its bytes are the path that it stands for.
    Link,
    /// It is something else, of which nothing can be had.
    Other,
}

/// What a file system says about something.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Facts {
    /// What it is.
    pub kind: Kind,
    /// How many bytes it has. For a directory it says nothing.
    pub size: u64,
    /// When it was changed, in nanoseconds since 1970.
    pub changed: u64,
    /// That it is a program. It is for showing: whether something is run is
    /// never decided by this.
    pub runs: bool,
}

/// What a change does if there is something of the new name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    /// It isn't made: the name has to be new.
    New,
    /// A file is replaced, and need not be there.
    Any,
    /// A file is replaced if it still has the content that the draft began
    /// with. It has to be there.
    Same,
}

/// Some bytes of a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Run<'v> {
    /// These.
    Bytes(&'v [u8]),
    /// So many noughts, which are nowhere on the disk.
    Noughts(u64),
}

/// How much a call may cost.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Allowed {
    /// How often it may read from the disk.
    pub reads: u32,
    /// By when it has to be done, by the time counter.
    pub until: u64,
}

/// A file system that can be read.
pub trait Volume {
    /// Something in it, as it was found: what is had of it later is what it
    /// was then, whatever has become of its name.
    type Node: Copy;

    /// A call begins, which may cost no more than this.
    fn begins(&mut self, allowed: Allowed);

    /// How often the disk was read since then.
    fn reads(&self) -> u32;

    /// Something was found damaged. It may have been read wrong, once: it
    /// is not to be so for everybody from now on, but to be read again.
    fn doubts(&mut self);

    /// The directory that everything is in.
    ///
    /// # Errors
    /// [`Wrong`], but not for want of a name; so for all of these.
    fn root(&mut self) -> Result<Self::Node, Wrong>;

    /// What it is.
    fn facts(&self, node: &Self::Node) -> Facts;

    /// What has this name in that directory. The name is one
    /// ([`names::is_name`]).
    ///
    /// # Errors
    /// [`Wrong::Nothing`] if there is none.
    fn child(&mut self, directory: &Self::Node, name: &[u8]) -> Result<Self::Node, Wrong>;

    /// Bytes of a file or a link from this one on, which is before its end:
    /// as many as there are at hand, but one at least.
    ///
    /// # Errors
    /// [`Wrong`].
    fn read(&mut self, file: &Self::Node, from: u64) -> Result<Run<'_>, Wrong>;

    /// Give `each` the names in a directory from there on, as the disk has
    /// them, until it takes one no more. `from` is always at the next one
    /// that was not taken, and at [`calls::END`] behind the last. It comes
    /// from a client and can be anything.
    ///
    /// # Errors
    /// [`Wrong`]. What was given before that is good.
    fn list(
        &mut self,
        directory: &Self::Node,
        from: &mut [u64; 2],
        each: impl FnMut(&[u8]) -> bool,
    ) -> Result<(), Wrong>;
}

#[cfg(test)]
mod tests;
