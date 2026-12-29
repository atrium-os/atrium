//! Naming the apps that connect to forum-wm's sockets: the launch registry,
//! read once and again only when the file changes, and a cap on how many
//! connections are served at once, so a flood of connections can't make
//! forum-wm read the registry or start a thread for each.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The registry as of its last change.
pub struct RegistryCache {
    path: String,
    /// The file as last read: (device, inode, size, modified, changed).
    seen: Option<(u64, u64, u64, SystemTime, i64, i64)>,
    registry: portcullis_peer::AppRegistry,
}

impl RegistryCache {
    pub fn new(path: impl Into<String>) -> RegistryCache {
        RegistryCache { path: path.into(), seen: None, registry: portcullis_peer::AppRegistry::default() }
    }

    /// The registry, read again if the file changed. An unreadable file
    /// names no one.
    pub fn get(&mut self) -> &portcullis_peer::AppRegistry {
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::metadata(&self.path).ok().and_then(|m| Some((m.dev(), m.ino(), m.len(), m.modified().ok()?, m.ctime(), m.ctime_nsec())));
        if now.is_none() || now != self.seen {
            self.registry = match now {
                Some(_) => portcullis_peer::AppRegistry::load(&self.path).unwrap_or_default(),
                None => portcullis_peer::AppRegistry::default(),
            };
            self.seen = now;
        }
        &self.registry
    }
}

/// Whether `uid` runs for another person than `me` does, or is listed for two. The sockets are at
/// the same paths for everybody, so with several people signed in a program
/// of one who is away finds the window manager of the one in front there.
/// Its connection is closed without a word: a refusal would stand, and its
/// own is there again when its person is back.
pub fn anothers(registry: &portcullis_peer::AppRegistry, me: u32, uid: u32) -> bool {
    let person = |u| registry.resolve(u).map(|(p, _)| p);
    registry.disputed(uid) || matches!((person(me), person(uid)), (Some(a), Some(b)) if a != b)
}

/// Connections being served, in all and per uid; a [`Slot`] gives its
/// place back when dropped.
#[derive(Clone, Default)]
pub struct Slots {
    total: Arc<AtomicUsize>,
    per_uid: Arc<Mutex<HashMap<u32, usize>>>,
}

pub struct Slot {
    slots: Slots,
    uid: u32,
}

impl Slots {
    /// A place for `uid`, if it holds fewer than `per_uid` and all hold
    /// fewer than `max`.
    pub fn take(&self, uid: u32, per_uid: usize, max: usize) -> Option<Slot> {
        let mut held = self.per_uid.lock().unwrap_or_else(|p| p.into_inner());
        let mine = held.get(&uid).copied().unwrap_or(0);
        if mine >= per_uid {
            return None;
        }
        self.total.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < max).then_some(n + 1)).ok()?;
        held.insert(uid, mine + 1);
        Some(Slot { slots: self.clone(), uid })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.slots.total.fetch_sub(1, Ordering::AcqRel);
        let mut held = self.slots.per_uid.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = held.get_mut(&self.uid) {
            *n -= 1;
            if *n == 0 {
                held.remove(&self.uid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_persons_programs_are_told_apart() {
        let r = portcullis_peer::AppRegistry::parse("50001 ana org.atrium.forum-wm session\n50002 ana org.x.mail\n50003 ben org.x.mail\n");
        assert!(anothers(&r, 50001, 50003));
        let two = portcullis_peer::AppRegistry::parse("50001 ana org.atrium.forum-wm session\n50002 ben org.x.mail\n50002 ana org.x.mail\n");
        assert!(anothers(&two, 50001, 50002), "listed for two people, it is neither's");
        assert!(!anothers(&r, 50001, 50002) && !anothers(&r, 50001, 50001));
        assert!(!anothers(&r, 50001, 0), "a uid the registry doesn't know is each server's to judge");
        assert!(!anothers(&r, 1001, 50003), "run by hand, forum-wm is nobody's");
    }

    #[test]
    fn slots_are_capped_per_uid_and_in_all_and_given_back() {
        let s = Slots::default();
        let a = s.take(1, 2, 3).unwrap();
        let _b = s.take(1, 2, 3).unwrap();
        assert!(s.take(1, 2, 3).is_none(), "uid 1 holds its two");
        let _c = s.take(2, 2, 3).unwrap();
        assert!(s.take(3, 2, 3).is_none(), "three in all");
        drop(a);
        assert!(s.take(3, 2, 3).is_some());
    }

    #[test]
    fn the_registry_is_read_again_only_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("forum-peers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("registry");
        let mut c = RegistryCache::new(path.to_string_lossy());
        assert!(c.get().resolve(50001).is_none(), "no file names no one");
        std::fs::write(&path, "50001 alice org.example.a\n").unwrap();
        assert_eq!(c.get().resolve(50001).map(|(_, a)| a.to_string()), Some("org.example.a".into()));
        std::fs::write(&path, "50001 alice org.example.a\n50002 alice org.example.bb\n").unwrap();
        assert!(c.get().resolve(50002).is_some(), "a change is seen");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
