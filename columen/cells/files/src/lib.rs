//! Files, for any file system (docs/spec/columen-store.md): the calls
//! about them, the service that keeps clients apart, the reading of a disk
//! that is not trusted, and a client's side. A file system is a
//! [`Volume`], and is asked for nothing else.
#![cfg_attr(not(test), no_std)]

pub mod blocks;
pub mod calls;
pub mod client;
pub mod names;
#[cfg(target_os = "none")]
pub mod program;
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
    /// There is no room for that, and freeing what nobody needs gives none:
    /// a file, or this file system, can't have as much.
    NoRoom,
    /// The disk has no free blocks for that, as far as is known. The same
    /// can be asked again after [`Volume::frees`].
    NoBlocks,
    /// Nothing on this volume can be changed here, and why.
    ReadOnly(Damage),
    /// This one thing can't be changed here, by what it is.
    Fixed,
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

/// What a client has open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Held<'a, N, D> {
    /// Something that was found.
    Node(&'a N),
    /// A draft.
    Draft(&'a D),
}

/// The time of a change, in nanoseconds since 1970, by whoever makes it.
pub type Time = u64;

const ONLY_READ: Wrong = Wrong::ReadOnly(Damage {
    what: "a file system that is only read here",
    at: 0,
});

/// A file system. One that is only read has none of the calls from
/// [`Volume::pens`] on.
///
/// Each change is on the disk for certain when it is answered, or is not
/// made at all; only after [`Wrong::Unsure`] nobody knows. After
/// [`Wrong::Later`] the same is to be asked again.
pub trait Volume {
    /// Something in it, as it was found: what is had of it later is what it
    /// was then, whatever has become of its name.
    type Node: Copy;
    /// A file that has no name yet, as it is without what a pen has of it.
    type Draft: Copy;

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

    /// Whether both are the same directory, though perhaps found at
    /// different times.
    fn is_same(&self, one: &Self::Node, other: &Self::Node) -> bool;

    /// Whether these are one name in this file system.
    fn is_like(&self, one: &[u8], other: &[u8]) -> bool {
        one == other
    }

    /// Something about the volume that is to be said in the log and wasn't
    /// yet: each is given once.
    fn notes(&mut self) -> Option<&'static str> {
        None
    }

    /// How many drafts can be written at a time. Each has a pen, by its
    /// number below this, with what was written of it last; a pen has
    /// nothing of any other then.
    fn pens(&self) -> usize {
        0
    }

    /// A draft that begins as this file, or empty.
    ///
    /// # Errors
    /// [`Wrong`].
    fn drafts(&mut self, _file: Option<&Self::Node>) -> Result<Self::Draft, Wrong> {
        Err(ONLY_READ)
    }

    /// Write bytes, one at least, into a draft from this one on. The
    /// answer: how many were written, one at least.
    ///
    /// # Errors
    /// [`Wrong`].
    fn writes(
        &mut self,
        _pen: usize,
        _draft: &mut Self::Draft,
        _at: u64,
        _bytes: &[u8],
    ) -> Result<usize, Wrong> {
        Err(ONLY_READ)
    }

    /// Have it end here.
    ///
    /// # Errors
    /// [`Wrong`].
    fn cuts(&mut self, _pen: usize, _draft: &mut Self::Draft, _size: u64) -> Result<(), Wrong> {
        Err(ONLY_READ)
    }

    /// Have all of the draft in itself, and nothing in the pen. The answer:
    /// the draft as a file that can be read.
    ///
    /// # Errors
    /// [`Wrong`].
    fn rests(&mut self, _pen: usize, _draft: &mut Self::Draft) -> Result<Self::Node, Wrong> {
        Err(ONLY_READ)
    }

    /// Whatever this pen has is wanted no more.
    fn drops(&mut self, _pen: usize) {}

    /// Have a file of this name be what the draft is: whether it is new is
    /// up to `how`. The answer: what it is. The draft is one of that file
    /// then.
    ///
    /// # Errors
    /// [`Wrong`].
    fn keeps(
        &mut self,
        _pen: usize,
        _draft: &mut Self::Draft,
        _name: (&Self::Node, &[u8]),
        _how: How,
        _runs: bool,
        _time: Time,
    ) -> Result<Facts, Wrong> {
        Err(ONLY_READ)
    }

    /// Make a directory.
    ///
    /// # Errors
    /// [`Wrong`].
    fn makes_directory(&mut self, _name: (&Self::Node, &[u8]), _time: Time) -> Result<(), Wrong> {
        Err(ONLY_READ)
    }

    /// Remove what has this name, unless it is a directory with names.
    ///
    /// # Errors
    /// [`Wrong`].
    fn removes(&mut self, _name: (&Self::Node, &[u8]), _time: Time) -> Result<(), Wrong> {
        Err(ONLY_READ)
    }

    /// What has the first name has the second one instead.
    ///
    /// # Errors
    /// [`Wrong`].
    fn moves(
        &mut self,
        _name: (&Self::Node, &[u8]),
        _new: (&Self::Node, &[u8]),
        _how: How,
        _time: Time,
    ) -> Result<(), Wrong> {
        Err(ONLY_READ)
    }

    /// Go on for one step with freeing what nobody needs. `held` is all
    /// that anybody has open, whose content is needed. Whether there is
    /// more to do at once.
    ///
    /// # Errors
    /// [`Wrong`].
    fn tends<'a>(
        &mut self,
        _held: impl Iterator<Item = Held<'a, Self::Node, Self::Draft>>,
    ) -> Result<bool, Wrong>
    where
        Self::Node: 'a,
        Self::Draft: 'a,
    {
        Err(ONLY_READ)
    }

    /// Go on for one step as [`Volume::tends`] does, for somebody who was
    /// told [`Wrong::NoBlocks`]: `since` is what this gave them the last
    /// time, if they are asking for the same thing again. The answer is
    /// something as long as it may help to ask once more. It is nothing
    /// when all has been freed that nobody needed when they first asked.
    ///
    /// # Errors
    /// [`Wrong`].
    fn frees<'a>(
        &mut self,
        _since: Option<u64>,
        _held: impl Iterator<Item = Held<'a, Self::Node, Self::Draft>>,
    ) -> Result<Option<u64>, Wrong>
    where
        Self::Node: 'a,
        Self::Draft: 'a,
    {
        Ok(None)
    }

    /// How many bytes can be written now, as far as is known, without
    /// anything being freed before.
    fn room(&self) -> u64 {
        0
    }
}

#[cfg(test)]
mod tests;
