//! A picture of the screen for forum-wm (screenshot.md §3.1): the region
//! to take, the copy with what must never be in a picture painted over, and
//! the sealed memfd it is handed in. frescod takes the pixels from the frame
//! it just put on screen, so the picture is what was shown, not a separate
//! render.
//!
//! What is never in a picture: a surface marked capture-excluded is a flat
//! grey box, and a protected video layer is black. Painting happens on the
//! copy after the frame is read, over each such surface's whole screen
//! rect, so a window on top of an excluded one is greyed where they overlap
//! too: it fails closed.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// The most pixels in one picture (128 MiB of BGRA).
pub const MAX_PIXELS: u64 = 1 << 25;
/// Most pictures in any one second.
pub const PER_SECOND: usize = 4;
/// The grey an excluded surface is painted (BGRA).
pub const HIDDEN: [u8; 4] = [0x6b, 0x6b, 0x6b, 0xff];
/// Protected video (BGRA).
pub const BLACK: [u8; 4] = [0, 0, 0, 0xff];

/// What to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    Screen,
    /// One window on its own (composed by the renderer, see
    /// [`cover_alone`]); [`cut`] refuses it.
    Surface(u32),
    /// `[x, y, w, h]` in screen pixels.
    Rect([i32; 4]),
}

/// Why no picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    UnknownSurface,
    Empty,
    TooLarge,
    TooOften,
    Busy,
    /// The frame couldn't be read or handed over.
    Failed(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::UnknownSurface => write!(f, "no such surface on screen"),
            Refused::Empty => write!(f, "the region is empty"),
            Refused::TooLarge => write!(f, "more than {MAX_PIXELS} pixels"),
            Refused::TooOften => write!(f, "more than {PER_SECOND} pictures a second"),
            Refused::Busy => write!(f, "a picture is already being taken"),
            Refused::Failed(e) => write!(f, "{e}"),
        }
    }
}

/// One surface as it was put on screen, bottom to top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layer {
    pub id: u32,
    /// x0, y0, x1, y1 (exclusive end), screen pixels.
    pub rect: [i32; 4],
    pub excluded: bool,
}

/// The frame just shown: BGRA rows.
pub struct Frame<'a> {
    pub px: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Bytes per row, at least `width * 4`.
    pub stride: usize,
}

/// A picture, BGRA rows `width * 4` bytes apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub px: Vec<u8>,
}

fn clip(r: [i32; 4], w: u32, h: u32) -> [i32; 4] {
    let (w, h) = (i32::try_from(w).unwrap_or(i32::MAX), i32::try_from(h).unwrap_or(i32::MAX));
    [r[0].clamp(0, w), r[1].clamp(0, h), r[2].clamp(0, w), r[3].clamp(0, h)]
}

/// The rect to take (x0, y0, x1, y1), on the screen and within bounds.
pub fn region(what: What, width: u32, height: u32, layers: &[Layer]) -> Result<[i32; 4], Refused> {
    let r = match what {
        What::Screen => [0, 0, i32::try_from(width).unwrap_or(i32::MAX), i32::try_from(height).unwrap_or(i32::MAX)],
        What::Surface(id) => layers.iter().find(|l| l.id == id).ok_or(Refused::UnknownSurface)?.rect,
        What::Rect([x, y, w, h]) => {
            if w <= 0 || h <= 0 {
                return Err(Refused::Empty);
            }
            [x, y, x.saturating_add(w), y.saturating_add(h)]
        }
    };
    let r = clip(r, width, height);
    if r[2] <= r[0] || r[3] <= r[1] {
        return Err(Refused::Empty);
    }
    let px = u64::from((r[2] - r[0]).unsigned_abs()) * u64::from((r[3] - r[1]).unsigned_abs());
    if px > MAX_PIXELS {
        return Err(Refused::TooLarge);
    }
    Ok(r)
}

/// Whether surface `id` is kept out of pictures: it, or a window it hangs
/// from (a pop-up's parent, a slot's parent), was marked so. `of` gives a
/// surface's own mark and its parent. The walk is bounded, so a cycle can't
/// hang it; past the bound the answer is yes.
pub fn excluded(id: u32, of: &dyn Fn(u32) -> Option<(bool, Option<u32>)>) -> bool {
    let mut at = id;
    for _ in 0..16 {
        match of(at) {
            Some((true, _)) => return true,
            Some((false, Some(parent))) => at = parent,
            _ => return false,
        }
    }
    true
}

/// The surfaces as last put on screen, bottom to top, each with whether it
/// is kept out of pictures.
pub fn layers(comp: &crate::window::Compositor) -> Vec<Layer> {
    let of = |id: u32| -> Option<(bool, Option<u32>)> {
        let w = comp.windows.get(&u16::try_from(id).ok()?)?;
        let parent = w.popup.map(|p| p.parent).or(w.slot.map(|s| s.parent));
        Some((w.capture_excluded, parent.map(u32::from)))
    };
    comp.shown.iter().flatten().map(|l| Layer { id: u32::from(l.id), rect: l.rect, excluded: excluded(u32::from(l.id), &of) }).collect()
}

/// The window that says whether `id` may be in a picture: itself, or for a
/// scene under its parent the parent, whose own picture it is a part of
/// (`slot::kind::UNDER`). Grey over its place would hide the parent too.
pub fn judged_as(comp: &crate::window::Compositor, id: u32) -> u32 {
    let slot = u16::try_from(id).ok().and_then(|id| comp.windows.get(&id)).and_then(|w| w.slot);
    match slot {
        Some(s) if s.kind == fresco_protocol::slot::kind::UNDER => u32::from(s.parent),
        _ => id,
    }
}

/// Whether surface `id` is `root` or hangs from it (a pop-up or slot of
/// it, at any depth). The walk is bounded; past the bound the answer is no,
/// so a cycle leaves the surface out of the picture.
pub fn hangs_from(id: u32, root: u32, of: &dyn Fn(u32) -> Option<(bool, Option<u32>)>) -> bool {
    let mut at = id;
    for _ in 0..16 {
        if at == root {
            return true;
        }
        match of(at) {
            Some((_, Some(parent))) => at = parent,
            _ => return false,
        }
    }
    false
}

/// One window as a window's own picture sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    /// The window it hangs from (a pop-up's or slot's parent).
    pub parent: Option<u32>,
    /// Its client connection and that client's uid (0: unknown).
    pub owner: (u32, u32),
}

/// What window `root`'s own picture is made of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Family {
    /// Composed: `root` and what hangs from it that its own app drew.
    pub keep: std::collections::HashSet<u32>,
    /// Grey: what hangs from it that another client drew (a Limen picker
    /// or viewer in a slot, a pop-up hosted for another app). The host
    /// never sees an embed's pixels, so neither does its picture.
    pub foreign: std::collections::HashSet<u32>,
}

/// Whether two owners are one app instance: one connection, or one known
/// uid. An unknown uid matches only its own connection.
fn same_owner(a: (u32, u32), b: (u32, u32)) -> bool {
    a.0 == b.0 || (a.1 != 0 && a.1 == b.1)
}

/// [`Family`] of `root` among `ids`.
pub fn family_of(root: u32, ids: impl Iterator<Item = u32>, of: &dyn Fn(u32) -> Option<Member>) -> Family {
    let mut f = Family::default();
    let Some(r) = of(root) else { return f };
    let walk = |id: u32| of(id).map(|m| (false, m.parent));
    for id in ids.filter(|&id| hangs_from(id, root, &walk)) {
        match of(id) {
            Some(m) if same_owner(m.owner, r.owner) => f.keep.insert(id),
            _ => f.foreign.insert(id),
        };
    }
    f.keep.insert(root);
    f
}

/// [`Family`] of window `root` as the compositor has it now.
pub fn family(comp: &crate::window::Compositor, root: u32) -> Family {
    let of = |id: u32| -> Option<Member> {
        let w = comp.windows.get(&u16::try_from(id).ok()?)?;
        let parent = w.popup.map(|p| p.parent).or(w.slot.map(|s| s.parent));
        let owner = comp.windows.get(&u16::try_from(judged_as(comp, id)).ok()?)?;
        Some(Member { parent: parent.map(u32::from), owner: (owner.owner as u32, owner.owner_uid) })
    };
    family_of(root, comp.windows.keys().map(|&k| u32::from(k)), &of)
}

/// A surface picture composed alone (`px`, BGRA, of screen rect `r`) with
/// what must never be in it painted over: another client's windows that
/// hang from it grey, its own excluded members grey, and the protected
/// video of its members black. `protected` is (window, screen rect). The
/// picture is the window's own rect: a pop-up past its edge is cut there.
pub fn cover_alone(px: Vec<u8>, r: [i32; 4], layers: &[Layer], family: &Family, protected: &[(u32, [i32; 4])]) -> Result<Picture, Refused> {
    let (w, h) = ((r[2] - r[0]).max(0) as u32, (r[3] - r[1]).max(0) as u32);
    if px.len() != w as usize * h as usize * 4 {
        return Err(Refused::Failed("the composed picture is not its rect's size".into()));
    }
    let mut pic = Picture { width: w, height: h, px };
    for l in layers.iter().filter(|l| family.foreign.contains(&l.id) || (l.excluded && family.keep.contains(&l.id))) {
        paint(&mut pic, r, l.rect, HIDDEN);
    }
    for (_, p) in protected.iter().filter(|(win, _)| family.keep.contains(win)) {
        paint(&mut pic, r, *p, BLACK);
    }
    Ok(pic)
}

/// `region` of `frame`, with excluded surfaces grey and `protected` rects
/// black. A window's own picture is never cut from the screen (a
/// transparent window would show what is under it): it is refused here.
pub fn cut(frame: &Frame<'_>, what: What, layers: &[Layer], protected: &[[i32; 4]]) -> Result<Picture, Refused> {
    if let What::Surface(_) = what {
        return Err(Refused::Failed("a window's picture is composed on its own".into()));
    }
    if frame.stride < frame.width as usize * 4 || frame.px.len() < frame.stride * frame.height as usize {
        return Err(Refused::Failed("the frame is smaller than it says".into()));
    }
    let r = region(what, frame.width, frame.height, layers)?;
    let (w, h) = ((r[2] - r[0]) as usize, (r[3] - r[1]) as usize);
    let mut px = Vec::with_capacity(w * h * 4);
    for y in r[1] as usize..r[3] as usize {
        let row = y * frame.stride + r[0] as usize * 4;
        px.extend_from_slice(&frame.px[row..row + w * 4]);
    }
    cover_screen(px, r, layers, protected)
}

/// Screen rect `r` as read from the frame (`px`, BGRA rows `width * 4`
/// apart) with excluded surfaces grey and `protected` rects black.
pub fn cover_screen(px: Vec<u8>, r: [i32; 4], layers: &[Layer], protected: &[[i32; 4]]) -> Result<Picture, Refused> {
    let (w, h) = ((r[2] - r[0]).max(0) as u32, (r[3] - r[1]).max(0) as u32);
    if px.len() != w as usize * h as usize * 4 {
        return Err(Refused::Failed("the frame read is not its rect's size".into()));
    }
    let mut pic = Picture { width: w, height: h, px };
    for l in layers.iter().filter(|l| l.excluded) {
        paint(&mut pic, r, l.rect, HIDDEN);
    }
    for p in protected {
        paint(&mut pic, r, *p, BLACK);
    }
    Ok(pic)
}

/// Fill the part of screen rect `s` that falls in the picture (which is
/// screen rect `r`).
fn paint(pic: &mut Picture, r: [i32; 4], s: [i32; 4], c: [u8; 4]) {
    let x0 = s[0].max(r[0]) - r[0];
    let y0 = s[1].max(r[1]) - r[1];
    let x1 = s[2].min(r[2]) - r[0];
    let y1 = s[3].min(r[3]) - r[1];
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let w = pic.width as usize;
    for y in y0 as usize..y1 as usize {
        for x in x0 as usize..x1 as usize {
            let at = (y * w + x) * 4;
            pic.px[at..at + 4].copy_from_slice(&c);
        }
    }
}

/// `bytes` in a new memfd that no one can change, grow or shrink, nor
/// unseal: what forum-wm hands on is what frescod took.
pub fn sealed_memfd(bytes: &[u8]) -> io::Result<OwnedFd> {
    use std::io::Write;
    // SAFETY: the name is a NUL-terminated C string literal; memfd_create
    // reads only it and returns a new descriptor or -1.
    let fd = unsafe { libc::memfd_create(c"fresco-capture".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by memfd_create and is owned by no one else.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut f = std::fs::File::from(owned);
    f.write_all(bytes)?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
    use std::os::fd::AsRawFd;
    // SAFETY: `f` holds a live descriptor; F_ADD_SEALS takes an int argument.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedFd::from(f))
}

/// Pictures in the last second, and whether one is being taken.
#[derive(Debug, Default)]
pub struct Gate {
    taken: std::collections::VecDeque<Instant>,
    busy: bool,
}

impl Gate {
    pub const fn new() -> Gate {
        Gate { taken: std::collections::VecDeque::new(), busy: false }
    }

    /// May a picture start `now`? If so, it is counted and in flight until
    /// [`Gate::done`].
    pub fn start(&mut self, now: Instant) -> Result<(), Refused> {
        if self.busy {
            return Err(Refused::Busy);
        }
        while self.taken.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1)) {
            self.taken.pop_front();
        }
        if self.taken.len() >= PER_SECOND {
            return Err(Refused::TooOften);
        }
        self.taken.push_back(now);
        self.busy = true;
        Ok(())
    }

    pub fn done(&mut self) {
        self.busy = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 8x4 frame where each pixel's blue byte is its x and green its y.
    fn frame() -> Vec<u8> {
        let mut px = Vec::new();
        for y in 0..4u8 {
            for x in 0..8u8 {
                px.extend_from_slice(&[x, y, 9, 255]);
            }
        }
        px
    }

    fn at(p: &Picture, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * p.width + x) * 4) as usize;
        p.px[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn the_screen_is_the_frame_and_excluded_surfaces_are_grey() {
        let px = frame();
        let f = Frame { px: &px, width: 8, height: 4, stride: 32 };
        let layers = [
            Layer { id: 1, rect: [0, 0, 8, 4], excluded: false },
            Layer { id: 2, rect: [6, 2, 20, 20], excluded: true },
        ];
        let p = cut(&f, What::Screen, &layers, &[[0, 0, 1, 1]]).unwrap();
        assert_eq!((p.width, p.height), (8, 4));
        assert_eq!(at(&p, 3, 1), [3, 1, 9, 255], "an ordinary pixel is as shown");
        assert_eq!(at(&p, 6, 2), HIDDEN, "an excluded surface is grey");
        assert_eq!(at(&p, 7, 3), HIDDEN);
        assert_eq!(at(&p, 5, 3), [5, 3, 9, 255]);
        assert_eq!(at(&p, 0, 0), BLACK, "protected video is black");
    }

    #[test]
    fn a_window_s_picture_is_never_cut_from_the_screen() {
        let px = frame();
        let f = Frame { px: &px, width: 8, height: 4, stride: 32 };
        let layers = [Layer { id: 2, rect: [2, 0, 6, 4], excluded: false }];
        assert!(matches!(cut(&f, What::Surface(2), &layers, &[]), Err(Refused::Failed(_))));
        // Its rect, for the composed picture, is the window's own.
        assert_eq!(region(What::Surface(2), 8, 4, &layers), Ok([2, 0, 6, 4]));
        assert_eq!(region(What::Surface(9), 8, 4, &layers), Err(Refused::UnknownSurface));
    }

    #[test]
    fn rects_are_clipped_and_bounded() {
        assert_eq!(region(What::Rect([-5, -5, 10, 10]), 8, 4, &[]), Ok([0, 0, 5, 4]));
        assert_eq!(region(What::Rect([9, 0, 4, 4]), 8, 4, &[]), Err(Refused::Empty));
        assert_eq!(region(What::Rect([0, 0, 0, 4]), 8, 4, &[]), Err(Refused::Empty));
        assert_eq!(region(What::Rect([i32::MAX, 0, i32::MAX, 4]), 8, 4, &[]), Err(Refused::Empty));
        assert_eq!(region(What::Screen, 1 << 13, 1 << 12, &[]), Ok([0, 0, 1 << 13, 1 << 12]), "2^25 pixels is allowed");
        assert_eq!(region(What::Screen, (1 << 13) + 1, 1 << 12, &[]), Err(Refused::TooLarge));
    }

    #[test]
    fn a_short_frame_is_refused_not_read_past() {
        let px = vec![0u8; 31];
        let f = Frame { px: &px, width: 8, height: 1, stride: 32 };
        assert!(matches!(cut(&f, What::Screen, &[], &[]), Err(Refused::Failed(_))));
        let f = Frame { px: &px, width: 8, height: 1, stride: 16 };
        assert!(matches!(cut(&f, What::Screen, &[], &[]), Err(Refused::Failed(_))));
    }

    #[test]
    fn the_memfd_is_sealed() {
        use std::io::{Read, Seek, Write};
        let fd = sealed_memfd(b"picture").unwrap();
        let mut f = std::fs::File::from(fd);
        let mut s = String::new();
        f.seek(std::io::SeekFrom::Start(0)).unwrap();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "picture");
        assert!(f.write_all(b"x").is_err(), "it can't be written");
        assert!(f.set_len(1).is_err(), "it can't shrink");
        assert!(f.set_len(100).is_err(), "it can't grow");
    }

    #[test]
    fn exclusion_follows_the_window_a_surface_hangs_from() {
        // 1 excluded; 2 a pop-up of 1; 3 a slot child of 2; 4 on its own;
        // 5 and 6 each other's parent.
        let of = |id: u32| match id {
            1 => Some((true, None)),
            2 => Some((false, Some(1))),
            3 => Some((false, Some(2))),
            4 => Some((false, None)),
            5 => Some((false, Some(6))),
            6 => Some((false, Some(5))),
            _ => None,
        };
        assert!(excluded(1, &of));
        assert!(excluded(2, &of), "a pop-up of an excluded window");
        assert!(excluded(3, &of), "and what hangs from that");
        assert!(!excluded(4, &of));
        assert!(excluded(5, &of), "a cycle fails closed");
    }

    #[test]
    fn a_window_s_family_is_what_hangs_from_it() {
        // 2 is the window, 3 its pop-up, 4 a slot in the pop-up, 5 another
        // app's window, 6 and 7 a cycle.
        let of = |id: u32| match id {
            2 => Some((false, None)),
            3 => Some((false, Some(2))),
            4 => Some((false, Some(3))),
            5 => Some((false, None)),
            6 => Some((false, Some(7))),
            7 => Some((false, Some(6))),
            _ => None,
        };
        assert!([2, 3, 4].iter().all(|&id| hangs_from(id, 2, &of)));
        assert!(!hangs_from(5, 2, &of) && !hangs_from(2, 3, &of));
        assert!(!hangs_from(6, 2, &of), "a cycle is left out");
    }

    #[test]
    fn an_alone_picture_covers_only_its_own_members() {
        let r = [0, 0, 4, 2];
        let layers = [
            Layer { id: 2, rect: [0, 0, 4, 2], excluded: false },
            Layer { id: 3, rect: [0, 0, 1, 1], excluded: true },
            Layer { id: 5, rect: [3, 0, 4, 1], excluded: true },
            Layer { id: 6, rect: [2, 0, 3, 1], excluded: false },
        ];
        let fam = Family { keep: [2, 3].into(), foreign: [6].into() };
        let p = cover_alone(vec![9; 32], r, &layers, &fam, &[(2, [1, 1, 2, 2]), (5, [3, 1, 4, 2])]).unwrap();
        assert_eq!(at(&p, 0, 0), HIDDEN, "its own excluded pop-up is grey");
        assert_eq!(at(&p, 2, 0), HIDDEN, "another client's slot in it is grey");
        assert_eq!(at(&p, 1, 1), BLACK, "its own protected video is black");
        assert_eq!(at(&p, 3, 0), [9; 4], "another app's marks don't reach it");
        assert_eq!(at(&p, 3, 1), [9; 4]);
        assert!(cover_alone(vec![0; 3], r, &layers, &fam, &[]).is_err());
    }

    #[test]
    fn a_picker_in_a_window_s_slot_is_not_the_window_s() {
        // 2 is the app's window (client 1, uid 50010); 3 its own pop-up;
        // 4 a Limen picker bound in its slot (client 7, uid 65022); 8 a
        // pop-up of the picker; 9 a pop-up hosted for another app (client 5,
        // uid 50020); 10 a second connection of the same app instance.
        let of = |id: u32| {
            let m = |parent, owner| Some(Member { parent, owner });
            match id {
                2 => m(None, (1, 50010)),
                3 => m(Some(2), (1, 50010)),
                4 => m(Some(2), (7, 65022)),
                8 => m(Some(4), (7, 65022)),
                9 => m(Some(3), (5, 50020)),
                10 => m(Some(2), (4, 50010)),
                11 => m(None, (1, 50010)),
                _ => None,
            }
        };
        let f = family_of(2, [2, 3, 4, 8, 9, 10, 11].into_iter(), &of);
        assert_eq!(f.keep, [2, 3, 10].into());
        assert_eq!(f.foreign, [4, 8, 9].into(), "the picker, its pop-up and a hosted pop-up are grey");
        // An unknown uid is one connection only.
        let of0 = |id: u32| match id {
            2 => Some(Member { parent: None, owner: (1, 0) }),
            3 => Some(Member { parent: Some(2), owner: (2, 0) }),
            _ => None,
        };
        assert_eq!(family_of(2, [2, 3].into_iter(), &of0).foreign, [3].into());
    }

    #[test]
    fn a_scene_under_a_window_is_in_its_picture_and_a_slot_over_it_is_not() {
        use fresco_protocol::slot::kind;
        let mut c = crate::window::Compositor::new();
        let game = c.create(1, (800, 600));
        let [scene, picker] = [2, 3].map(|owner| {
            let w = c.create(owner, (10, 10));
            c.hide(w);
            w
        });
        for (w, uid) in [(game, 50010), (scene, 50011), (picker, 65022)] {
            c.windows.get_mut(&w).unwrap().owner_uid = uid;
        }
        let r = Some([0.0, 0.0, 800.0, 600.0]);
        c.bind_slot(scene, game, kind::UNDER, r, 0).unwrap();
        c.bind_slot(picker, game, kind::PLAIN, r, 0).unwrap();
        let [game, scene, picker] = [game, scene, picker].map(u32::from);
        let f = family(&c, game);
        assert_eq!((f.keep, f.foreign), ([game, scene].into(), [picker].into()));
        assert_eq!([game, scene, picker, 999].map(|id| judged_as(&c, id)), [game, game, picker, 999]);
        // As a plain slot it is another client's picture.
        c.bind_slot(scene as u16, game as u16, kind::PLAIN, r, 0).unwrap();
        assert_eq!(family(&c, game).foreign, [scene, picker].into());
    }

    #[test]
    fn four_a_second_and_one_at_a_time() {
        let mut g = Gate::default();
        let t = Instant::now();
        g.start(t).unwrap();
        assert_eq!(g.start(t), Err(Refused::Busy));
        g.done();
        for _ in 1..PER_SECOND {
            g.start(t).unwrap();
            g.done();
        }
        assert_eq!(g.start(t + Duration::from_millis(500)), Err(Refused::TooOften));
        assert!(g.start(t + Duration::from_secs(1)).is_ok());
    }
}
