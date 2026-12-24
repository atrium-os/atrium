//! A game's saves: small named files in the game's own lasting data.
//!
//! On Atrium that is the game's home in its jail, which portcullisd keeps
//! in the person's (or persona's) key group; a game started without one has
//! nowhere to save and is told so. A save replaces the one before it whole
//! or not at all: it is written beside its name and moved over it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

/// The most one save may hold.
pub const MAX_SAVE: usize = 1 << 20;
const MAGIC: &[u8; 8] = b"LUDUSSAV";
const HEADER: usize = 8 + 4 + 8;

/// Where a game's saves are.
pub struct Saves {
    dir: PathBuf,
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

/// FNV-1a, 64 bits: finds a save damaged at rest. Not a secret and not a
/// proof of who wrote it; the directory is the game's own.
fn sum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
}

fn checked(name: &str) -> io::Result<()> {
    let plain = !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if plain {
        Ok(())
    } else {
        Err(invalid("a save's name is 1 to 64 of a-z, 0-9 and -"))
    }
}

impl Saves {
    /// The game's own saves, under its home. `None` where the game has no
    /// lasting data: no home, or one that is not a directory.
    pub fn of_this_game() -> Option<Self> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)?;
        if !home.is_absolute() || !home.is_dir() {
            return None;
        }
        Some(Self { dir: home.join("saves") })
    }

    /// Saves kept in `dir`, which is made on the first write.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Replace the save called `name` with `bytes`.
    pub fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        checked(name)?;
        if bytes.len() > MAX_SAVE {
            return Err(invalid("a save holds at most 1 MiB"));
        }
        fs::create_dir_all(&self.dir)?;
        let length = u32::try_from(bytes.len()).map_err(|_| invalid("a save holds at most 1 MiB"))?;
        let part = self.dir.join(format!("{name}.part"));
        // A part left by a game that died while saving is stale.
        match fs::remove_file(&part) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
        file.write_all(MAGIC)?;
        file.write_all(&length.to_le_bytes())?;
        file.write_all(&sum(bytes).to_le_bytes())?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&part, self.dir.join(format!("{name}.save")))?;
        File::open(&self.dir)?.sync_all()
    }

    /// The save called `name`: `None` when there is none, an error when
    /// what is there is not a whole save.
    pub fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        checked(name)?;
        let file = match File::open(self.dir.join(format!("{name}.save"))) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut all = Vec::new();
        // One byte past the most a save can be, so that a longer file shows.
        file.take((HEADER + MAX_SAVE + 1) as u64).read_to_end(&mut all)?;
        let damaged = || io::Error::new(io::ErrorKind::InvalidData, "the save is damaged");
        let (head, body) = all.split_at_checked(HEADER).ok_or_else(damaged)?;
        let (magic, rest) = head.split_at(8);
        let (length, check) = rest.split_at(4);
        let length = u32::from_le_bytes(length.try_into().map_err(|_| damaged())?);
        let check = u64::from_le_bytes(check.try_into().map_err(|_| damaged())?);
        if magic != MAGIC || usize::try_from(length).ok() != Some(body.len()) || sum(body) != check {
            return Err(damaged());
        }
        Ok(Some(body.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ludus-save-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_save_reads_back_and_the_next_replaces_it_whole() {
        let dir = scratch("back");
        let saves = Saves::at(&dir);
        assert_eq!(saves.read("slot-1").unwrap(), None);
        saves.write("slot-1", b"first").unwrap();
        // A part left behind by a game that died mid-save is not in the way.
        fs::write(dir.join("slot-1.part"), b"half").unwrap();
        saves.write("slot-1", b"second, longer").unwrap();
        assert_eq!(saves.read("slot-1").unwrap().as_deref(), Some(&b"second, longer"[..]));
        assert!(!dir.join("slot-1.part").exists());
        saves.write("empty", b"").unwrap();
        assert_eq!(saves.read("empty").unwrap().as_deref(), Some(&b""[..]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_or_overlong_save_and_a_bad_name_are_refused() {
        let dir = scratch("bad");
        let saves = Saves::at(&dir);
        saves.write("slot", b"position").unwrap();
        let path = dir.join("slot.save");
        let whole = fs::read(&path).unwrap();
        for cut in 0..whole.len() {
            fs::write(&path, &whole[..cut]).unwrap();
            assert!(saves.read("slot").is_err(), "cut at {cut}");
        }
        for at in 0..whole.len() {
            let mut changed = whole.clone();
            changed[at] ^= 1;
            fs::write(&path, &changed).unwrap();
            assert!(saves.read("slot").is_err(), "changed at {at}");
        }
        let mut longer = whole.clone();
        longer.push(0);
        fs::write(&path, &longer).unwrap();
        assert!(saves.read("slot").is_err());
        fs::write(&path, &whole).unwrap();
        assert_eq!(saves.read("slot").unwrap().as_deref(), Some(&b"position"[..]));

        assert!(saves.write("slot", &vec![0; MAX_SAVE + 1]).is_err());
        for name in ["", "../slot", "a/b", "Slot", "a.b", &"x".repeat(65)] {
            assert!(saves.write(name, b"x").is_err(), "{name:?}");
            assert!(saves.read(name).is_err(), "{name:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
